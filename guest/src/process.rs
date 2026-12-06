use std::io::{self, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use command_fds::{CommandFdExt, FdMapping};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::time::timeout;

use crate::Input;

#[derive(Default)]
pub struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Capture {
    async fn drain(&mut self, mut stream: impl AsyncRead + Unpin) -> io::Result<()> {
        let mut buf = [0; 8192];
        loop {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            let keep = n.min(16384 - self.bytes.len());
            self.bytes.extend_from_slice(&buf[..keep]);
            self.truncated |= keep < n;
        }
    }

    pub fn text(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.bytes).into_owned();
        if self.truncated {
            text.push_str("… [truncated]");
        }
        text
    }
}

async fn forward_progress(
    mut reader: impl AsyncRead + Unpin,
    mut out: impl Write,
) -> io::Result<()> {
    const PREFIX: &[u8] = b"PLAYLET_PROGRESS ";
    let mut remaining = 384 << 10;
    let mut line = Vec::new();
    let mut oversized = false;
    let mut buf = [0; 4096];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        for part in buf[..n].split_inclusive(|&b| b == b'\n') {
            oversized |= line.len() + part.len() > 4096;
            if !oversized {
                line.extend_from_slice(part);
            }
            if !part.ends_with(b"\n") {
                continue;
            }
            let size = PREFIX.len() + line.len();
            if !oversized && size <= remaining {
                out.write_all(PREFIX)?;
                out.write_all(&line)?;
                out.flush()?;
                remaining -= size;
            }
            oversized = false;
            line.clear();
        }
    }
}

pub async fn execute(
    input: &Input,
    stdout: &mut Capture,
    stderr: &mut Capture,
) -> Result<ExitStatus> {
    let t = &input.task;
    t.validate()?;
    let (exe, args) = t.command.split_first().context("image has no command")?;
    let mut cmd = Command::new(exe);
    cmd.arg0(exe)
        .args(args)
        .current_dir(&t.workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in t.env.iter().filter_map(|entry| entry.split_once('=')) {
        cmd.env(name, value);
    }
    let progress = if input.progress {
        let (write, read) = pipe::pipe()?;
        cmd.fd_mappings(vec![FdMapping {
            parent_fd: write.into_blocking_fd()?,
            child_fd: 3,
        }])?;
        cmd.env("PLAYLET_PROGRESS_FD", "3");
        Some(read)
    } else {
        None
    };
    let mut child = tokio::process::Command::from(cmd)
        .kill_on_drop(true)
        .spawn()?;
    writeln!(io::stdout().lock(), "PLAYLET_STARTED")?;
    let mut stdin = child.stdin.take().context("missing child stdin")?;
    let out = child.stdout.take().context("missing child stdout")?;
    let err = child.stderr.take().context("missing child stderr")?;
    let io = async {
        tokio::try_join!(
            async move {
                let data = input.variables.as_ref().map_or("", |v| v.get());
                match stdin.write_all(data.as_bytes()).await {
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                    other => other,
                }
            },
            stdout.drain(out),
            stderr.drain(err)
        )
    };
    let progress = async {
        if let Some(read) = progress {
            forward_progress(read, io::stdout()).await?;
        }
        Ok::<_, io::Error>(())
    };
    tokio::pin!(io, progress);
    let mut io_done = false;
    let mut progress_done = false;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status?,
            result = &mut io, if !io_done => { result?; io_done = true; },
            result = &mut progress, if !progress_done => { result?; progress_done = true; },
        }
    };
    // Descendants may inherit these descriptors. Bound the drain after the direct child exits.
    let drain = async {
        tokio::try_join!(
            async {
                if !io_done {
                    (&mut io).await?;
                    io_done = true;
                }
                Ok::<_, io::Error>(())
            },
            async {
                if !progress_done {
                    (&mut progress).await?;
                }
                Ok(())
            }
        )
    };
    if let Ok(result) = timeout(Duration::from_secs(2), drain).await {
        result?;
    }
    if !io_done && status.success() {
        bail!("timed out draining image command pipes");
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::forward_progress;

    #[tokio::test]
    async fn progress_frames_are_bounded_and_cannot_replace_a_result() {
        let input = format!(
            "first\n{}\nPLAYLET_RESULT fake\nlast\nunfinished",
            "x".repeat(5000)
        );
        let mut out = Vec::new();
        forward_progress(input.as_bytes(), &mut out).await.unwrap();
        assert_eq!(out, b"PLAYLET_PROGRESS first\nPLAYLET_PROGRESS PLAYLET_RESULT fake\nPLAYLET_PROGRESS last\n");
        out.clear();
        let large = format!("{}\n", "x".repeat(500)).repeat(2000);
        forward_progress(large.as_bytes(), &mut out).await.unwrap();
        assert!((380_000..=384 << 10).contains(&out.len()));
    }
}
