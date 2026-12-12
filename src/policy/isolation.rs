//! What separates a sandbox from the host it runs on.
//!
//! An OpenShell gateway runs every sandbox on one compute driver, and the
//! driver is the boundary: the VM driver boots each sandbox in its own
//! libkrun micro-VM with its own guest kernel; the Kubernetes, Docker and
//! Podman drivers run it as containers on the host's kernel. In every case
//! the same `openshell-sandbox` runtime applies the profile's filesystem
//! (Landlock), syscall (seccomp) and network policy inside the boundary,
//! and the same supervisor authorizes each connection against the policy.
//!
//! A profile names the isolation it needs, so a policy can require it, and
//! Playlet refuses to provision on a gateway whose driver provides another.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::{DirectSource, ImageSource, Settings};

/// The boundary between a sandbox and its host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    /// Each sandbox in its own micro-VM with its own kernel. The gateway
    /// host needs hardware virtualization: KVM on Linux, on bare metal or in
    /// a VM with nested virtualization.
    #[default]
    Vm,
    /// Each sandbox in containers on the host's shared kernel, confined by
    /// namespaces, Landlock and seccomp. No virtualization needed.
    Container,
}

impl Isolation {
    /// The isolation a gateway's built-in compute driver provides. Extension
    /// drivers name their own boundary, so Playlet admits none of them.
    pub fn of_driver(name: &str) -> Option<Self> {
        match name {
            "vm" => Some(Self::Vm),
            "kubernetes" | "docker" | "podman" => Some(Self::Container),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vm => "vm",
            Self::Container => "container",
        }
    }
}

impl std::fmt::Display for Isolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Settings only one boundary can launch: OpenShell stages a rootfs archive
/// only for the VM driver, and the private container engine boots inside
/// the job's VM.
pub(super) fn admits(
    isolation: Isolation,
    source: &Option<ImageSource>,
    settings: &Settings,
) -> Result<()> {
    if isolation == Isolation::Container {
        ensure!(
            !matches!(
                source,
                Some(ImageSource::Direct(DirectSource::RootfsArchive(_)))
            ),
            "a rootfs archive boots only in a VM: container isolation runs an image or template"
        );
        ensure!(
            settings.container_engine.is_none(),
            "the private container engine runs only in a VM: container isolation has none"
        );
    }
    Ok(())
}
