// The host stages this static executable at /playlet-task in the workload's image.
mod process;

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use playlet::{
    CheckpointArchive, Outputs, Report, WorkspaceExport,
    protocol::{self, Envelope, ImageInput, MAX_CHECKPOINT},
};

/// Where the workload finds the workspace it resumes from.
const RESTORE_PATH: &str = "/tmp/playlet-restore.tgz";
/// Where the workload leaves the workspace to return.
const CHECKPOINT_PATH: &str = "/tmp/playlet-checkpoint.tgz";
/// Archive bytes per checkpoint frame. Three bytes encode into four characters
/// without padding, so 1536 bytes fill exactly one 2048-character frame.
const CHECKPOINT_CHUNK: usize = 1536;
/// The exit status of a guest that reached its invocation deadline, as timeout(1) reports.
const DEADLINE_EXIT: i32 = 124;
/// Whether the deadline is reached, set before anything is killed: from then on
/// the deadline alone ends the launcher, and the killed command has no result.
static EXPIRED: AtomicBool = AtomicBool::new(false);

fn save_checkpoint(path: &Path, mut output: impl Write) -> Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "invalid workspace checkpoint");
    let mut bytes = Vec::new();
    file.take(MAX_CHECKPOINT.get() as u64 + 1)
        .read_to_end(&mut bytes)?;
    let archive = CheckpointArchive::try_from(bytes)?;
    for chunk in archive.as_bytes().chunks(CHECKPOINT_CHUNK) {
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
            EXPIRED.store(true, Ordering::SeqCst);
            // Where signalling a group is allowed, this ends the launcher too.
            if killpg(group, Signal::SIGKILL).is_err() {
                kill_members(group);
            }
            std::process::exit(DEADLINE_EXIT);
        })?;
    Ok(())
}

/// Kill every other process of `group` by its own pid: `OpenShell` refuses a
/// workload any signal to a whole group. Looks again until none is left, since
/// one may fork while the others are found.
fn kill_members(group: nix::unistd::Pid) {
    for _ in 0..100 {
        let members: Vec<_> = std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .map(nix::unistd::Pid::from_raw)
            .filter(|pid| *pid != group && running_in(*pid, group))
            .collect();
        if members.is_empty() {
            return;
        }
        for pid in members {
            let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Whether `pid` is a live process of `group`, by /proc/PID/stat: after the
/// command's name in parentheses, its state, its parent and its group.
fn running_in(pid: nix::unistd::Pid, group: nix::unistd::Pid) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, fields)) = stat.rsplit_once(')') else {
        return false;
    };
    let mut fields = fields.split_whitespace();
    !matches!(fields.next(), None | Some("Z" | "X"))
        && fields.nth(1) == Some(group.to_string().as_str())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    arm_deadline()?;
    let mut input = Envelope::<ImageInput>::read_image_frame(io::stdin().lock())?.input;
    if let Some(archive) = input.workspace.restore.take() {
        restore_checkpoint(Path::new(RESTORE_PATH), &archive)?;
    }
    let mut stdout = process::Capture::default();
    let mut stderr = process::Capture::default();
    let result = process::execute(&input, &mut stdout, &mut stderr).await;
    while EXPIRED.load(Ordering::SeqCst) {
        std::thread::park();
    }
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
    if input.workspace.export == WorkspaceExport::Archive {
        save_checkpoint(Path::new(CHECKPOINT_PATH), &mut output)?;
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
