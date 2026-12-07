//! Stdin envelope and stdout framing shared by the executor and bundled guest.
use crate::Bytes;
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::io::{self, BufRead, Write};

pub const MAX_ENVELOPE: Bytes = Bytes::mib(36);
pub const MAX_CHECKPOINT: Bytes = Bytes::mib(20);
pub const STARTED: &str = "PLAYLET_STARTED";
pub const PROGRESS: &str = "PLAYLET_PROGRESS ";
pub const STATE: &str = "PLAYLET_STATE ";
pub const RESULT: &str = "PLAYLET_RESULT ";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope<T> {
    pub task_id: String,
    pub input: T,
}

impl<T: Serialize> Envelope<T> {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut buffer = EnvelopeBuffer(Vec::new());
        serde_json::to_writer(&mut buffer, self)?;
        Ok(buffer.0)
    }
}

struct EnvelopeBuffer(Vec<u8>);

impl Write for EnvelopeBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_ENVELOPE.get() - self.0.len() {
            return Err(io::Error::other(format!(
                "task envelope exceeds {MAX_ENVELOPE}"
            )));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// OpenShell keeps the main-process attachment open until the process exits.
// Compact JSON escapes newlines in strings, so LF terminates one image invocation.
const IMAGE_FRAME_END: u8 = b'\n';

impl<C: Serialize, V: Serialize> Envelope<ImageInput<C, V>> {
    pub fn encode_image_frame(&self) -> Result<Vec<u8>> {
        let mut bytes = self.encode()?;
        bytes.push(IMAGE_FRAME_END);
        Ok(bytes)
    }
}

impl Envelope<ImageInput> {
    pub fn read_image_frame(reader: impl BufRead) -> Result<Self> {
        let mut bytes = Vec::new();
        reader
            .take(MAX_ENVELOPE.get() as u64 + 1)
            .read_until(IMAGE_FRAME_END, &mut bytes)?;
        ensure!(
            bytes.pop() == Some(IMAGE_FRAME_END),
            "incomplete or oversized image task frame"
        );
        Ok(serde_json::from_slice(&bytes)?)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "C: Deserialize<'de>, V: Deserialize<'de>")
)]
pub struct ImageInput<C = crate::ImageCommand, V = Box<RawValue>> {
    pub task: C,
    #[serde(
        default,
        deserialize_with = "variables",
        skip_serializing_if = "Option::is_none"
    )]
    pub variables: Option<V>,
    pub progress: WorkloadProgress,
    #[serde(default, skip_serializing_if = "WorkspaceTransfer::is_empty")]
    pub workspace: WorkspaceTransfer,
}

/// Whether the workload's progress descriptor is forwarded to the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadProgress {
    /// The workload gets no progress descriptor.
    #[default]
    Ignored,
    /// Lines the workload writes to its progress descriptor reach the host.
    Forwarded,
}

/// Whether an image invocation returns the workspace it leaves behind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceExport {
    #[default]
    Discard,
    /// Return the workspace checkpoint the workload writes.
    Archive,
}

/// The workspace an image invocation starts from and what it returns. Only image
/// tasks have a workspace, so service envelopes cannot carry one.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceTransfer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<CheckpointArchive>,
    #[serde(default)]
    pub export: WorkspaceExport,
}

impl WorkspaceTransfer {
    fn is_empty(&self) -> bool {
        self.restore.is_none() && self.export == WorkspaceExport::Discard
    }
}

// Missing input gives the process empty stdin. An explicit null is JSON input.
fn variables<'de, D: serde::Deserializer<'de>, V: Deserialize<'de>>(
    de: D,
) -> Result<Option<V>, D::Error> {
    V::deserialize(de).map(Some)
}

/// A nonempty workspace archive within the transfer limit.
#[derive(Clone)]
pub struct CheckpointArchive(std::sync::Arc<[u8]>);

impl TryFrom<Vec<u8>> for CheckpointArchive {
    type Error = anyhow::Error;

    fn try_from(bytes: Vec<u8>) -> Result<Self> {
        ensure!(
            (1..=MAX_CHECKPOINT.get()).contains(&bytes.len()),
            "empty or oversized workspace checkpoint"
        );
        Ok(Self(bytes.into()))
    }
}

impl CheckpointArchive {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn decode(encoded: &[u8]) -> Result<Self> {
        ensure!(
            encoded.len() <= MAX_CHECKPOINT.get().div_ceil(3) * 4,
            "oversized workspace checkpoint"
        );
        STANDARD.decode(encoded)?.try_into()
    }
}

impl Serialize for CheckpointArchive {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(self.as_bytes()))
    }
}

impl<'de> Deserialize<'de> for CheckpointArchive {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let encoded = String::deserialize(de)?;
        Self::decode(encoded.as_bytes()).map_err(serde::de::Error::custom)
    }
}
