// The host stages this static executable at /playlet-task in the workload's image.
mod process;

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use playlet::{
    CheckpointArchive, Outputs, Report,
    protocol::{self, Envelope, ImageInput, MAX_CHECKPOINT_BYTES},
};

fn save_checkpoint(path: &Path, mut output: impl Write) -> Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "invalid workspace checkpoint");
    let mut bytes = Vec::new();
    file.take(MAX_CHECKPOINT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let archive = CheckpointArchive::try_from(bytes)?;
    // 1536 input bytes encode into exactly one 2048-character frame.
    for chunk in archive.as_bytes().chunks(1536) {
        writeln!(output, "{}{}", protocol::STATE, STANDARD.encode(chunk))?;
    }
    Ok(())
}

fn restore_checkpoint(path: &Path, archive: &CheckpointArchive) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(archive.as_bytes())?;
    Ok(())
}

// Arm before reading stdin. A lost attach can leave the input pipe open forever.
fn arm_deadline() -> Result<()> {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::{getpgrp, getpid, setpgid};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let ms: u64 = std::env::args()
        .nth(1)
        .context("missing invocation deadline")?
        .parse()?;
    let start = std::time::Instant::now();
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let remaining = Duration::from_millis(ms)
        .checked_sub(now)
        .filter(|d| !d.is_zero())
        .context("invocation expired")?;
    let group = getpid();
    if getpgrp() != group {
        setpgid(group, group)?;
    }
    std::thread::Builder::new()
        .name("deadline".into())
        .spawn(move || {
            std::thread::sleep(remaining.saturating_sub(start.elapsed()));
            let _ = killpg(group, Signal::SIGKILL);
            std::process::exit(124);
        })?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    arm_deadline()?;
    let mut envelope = Envelope::<ImageInput>::read_image_frame(io::stdin().lock())?;
    if let Some(archive) = envelope.checkpoint.as_mut().and_then(|c| c.archive.take()) {
        restore_checkpoint(Path::new("/tmp/playlet-restore.tgz"), &archive)?;
    }
    let input = envelope.input;
    let mut stdout = process::Capture::default();
    let mut stderr = process::Capture::default();
    let result = process::execute(&input, &mut stdout, &mut stderr).await;
    let code = result.as_ref().ok().and_then(|s| s.code()).unwrap_or(-1);
    let command = input.task.spec();
    let outputs = Outputs::from([
        ("image".into(), command.image.as_str().to_owned()),
        ("handle".into(), command.handle.clone()),
        ("exit_code".into(), code.to_string()),
        ("stdout".into(), stdout.text()),
        ("stderr".into(), stderr.text()),
    ]);
    let failure = match result {
        Ok(status) if status.success() => None,
        Ok(status) => Some(
            status
                .code()
                .map_or_else(|| status.to_string(), |n| format!("exit status {n}")),
        ),
        Err(error) => Some(error.to_string()),
    };
    let report = match failure {
        Some(message) => Report::failure(format!("Image command failed: {message}"), outputs)?,
        None => Report::success(outputs)?,
    };
    let mut output = io::stdout().lock();
    if envelope.checkpoint.is_some_and(|c| c.save) {
        save_checkpoint(Path::new("/tmp/playlet-checkpoint.tgz"), &mut output)?;
    }
    write!(output, "{}", protocol::RESULT)?;
    serde_json::to_writer(&mut output, &report)?;
    writeln!(output)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn workspace_transfer_uses_regular_files_and_refuses_existing_restore_targets() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("archive");
        let link = dir.path().join("link");
        let archive = CheckpointArchive::try_from(b"new".to_vec()).unwrap();
        symlink(&file, &link).unwrap();
        assert!(restore_checkpoint(&link, &archive).is_err());
        assert!(!file.exists());
        restore_checkpoint(&file, &archive).unwrap();
        assert!(restore_checkpoint(&file, &archive).is_err());
        let mut frames = Vec::new();
        assert!(save_checkpoint(&link, &mut frames).is_err());
        assert!(frames.is_empty());
        save_checkpoint(&file, &mut frames).unwrap();
        assert_eq!(frames, b"PLAYLET_STATE bmV3\n");
        assert_eq!(fs::read(file).unwrap(), b"new");
    }
}
