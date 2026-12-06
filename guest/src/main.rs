// The host stages this static executable at /playlet-task in the workload's image.
mod process;

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{json, value::RawValue};

#[derive(Deserialize)]
struct Input {
    task: playlet::ImageCommand,
    handle: String,
    #[serde(default, deserialize_with = "read_variables")]
    variables: Option<Box<RawValue>>,
    #[serde(default)]
    progress: bool,
}

// An explicit JSON null is input to the workload. An omitted field gives it empty stdin.
fn read_variables<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<Box<RawValue>>, D::Error> {
    Box::<RawValue>::deserialize(de).map(Some)
}

#[derive(Deserialize)]
struct Envelope {
    input: Input,
    checkpoint: Option<Checkpoint>,
}

#[derive(Deserialize)]
struct Checkpoint {
    archive: Option<String>,
    #[serde(default)]
    save: bool,
}

fn save_checkpoint(mut output: impl Write) -> Result<()> {
    const LIMIT: u64 = 20 << 20;
    let file = File::open("/tmp/playlet-checkpoint.tgz")?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && (1..=LIMIT).contains(&meta.len()),
        "invalid workspace checkpoint"
    );
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= LIMIT,
        "invalid checkpoint size"
    );
    // 1536 input bytes encode into exactly one 2048-character frame.
    for chunk in bytes.chunks(1536) {
        writeln!(output, "PLAYLET_STATE {}", STANDARD.encode(chunk))?;
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let envelope = Envelope::deserialize(&mut serde_json::Deserializer::from_reader(
        io::stdin().lock().take(36 << 20),
    ))?;
    if let Some(archive) = envelope
        .checkpoint
        .as_ref()
        .and_then(|c| c.archive.as_deref())
        && !archive.is_empty()
    {
        let bytes = STANDARD.decode(archive)?;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open("/tmp/playlet-restore.tgz")?
            .write_all(&bytes)?;
    }
    let input = envelope.input;
    let mut stdout = process::Capture::default();
    let mut stderr = process::Capture::default();
    let result = process::execute(&input, &mut stdout, &mut stderr).await;
    let code = result.as_ref().ok().and_then(|s| s.code()).unwrap_or(-1);
    let mut report = json!({"status":"success","outputs":{"image":input.task.image,"handle":input.handle,
        "exit_code":code.to_string(),"stdout":stdout.text(),"stderr":stderr.text()}});
    let failure = match result {
        Ok(status) if status.success() => None,
        Ok(status) => Some(
            status
                .code()
                .map_or_else(|| status.to_string(), |n| format!("exit status {n}")),
        ),
        Err(error) => Some(error.to_string()),
    };
    if let Some(message) = failure {
        report["status"] = json!("failure");
        report["message"] = json!(format!("Image command failed: {message}"));
    }
    let mut output = io::stdout().lock();
    if envelope.checkpoint.is_some_and(|c| c.save) {
        save_checkpoint(&mut output)?;
    }
    writeln!(output, "PLAYLET_RESULT {report}")?;
    Ok(())
}
