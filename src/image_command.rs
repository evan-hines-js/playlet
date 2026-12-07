//! A registered command is trusted host configuration. Workflow input is separate.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct PinnedImage(String);

impl TryFrom<String> for PinnedImage {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self> {
        ensure!(
            value.len() <= crate::task::MAX_OUTPUT_VALUE.get(),
            "image reference exceeds report limit"
        );
        let reference = value
            .parse::<oci_spec::distribution::Reference>()
            .context("invalid OCI image reference")?;
        ensure!(
            reference
                .digest()
                .is_some_and(|digest| digest.starts_with("sha256:")
                    && !digest.bytes().any(|b| b.is_ascii_uppercase())),
            "expected an image pinned by a lowercase SHA-256 digest"
        );
        Ok(Self(value))
    }
}

impl PinnedImage {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub handle: String,
    pub image: PinnedImage,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub workdir: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "CommandSpec")]
pub struct ImageCommand(CommandSpec);

impl TryFrom<CommandSpec> for ImageCommand {
    type Error = anyhow::Error;

    fn try_from(spec: CommandSpec) -> Result<Self> {
        ensure!(
            !spec.handle.is_empty() && spec.handle.len() <= crate::task::MAX_OUTPUT_VALUE.get(),
            "invalid image registration handle"
        );
        ensure!(
            !spec.program.is_empty()
                && !spec.program.contains('\0')
                && spec.args.iter().all(|arg| !arg.contains('\0')),
            "invalid image executable or arguments"
        );
        ensure!(
            spec.workdir.starts_with('/') && !spec.workdir.contains('\0'),
            "expected absolute image working directory"
        );
        ensure!(
            spec.env
                .iter()
                .all(|(k, v)| !k.is_empty() && !k.contains(['=', '\0']) && !v.contains('\0')),
            "invalid image environment"
        );
        Ok(Self(spec))
    }
}

impl ImageCommand {
    pub fn spec(&self) -> &CommandSpec {
        &self.0
    }
}
