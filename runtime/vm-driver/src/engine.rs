//! A private Docker engine for every job VM on this driver.
//!
//! The operator installs the engine bundle (Docker, gVisor, offline images and
//! `start-engine`) at [`ASSETS`] on the runner. Each launch attaches it as a
//! read-only guest share and adds a boot hook that mounts the share, checks
//! the digest of `start-engine` against the copy the driver read, and starts
//! the engine before the workload. Nothing from the job or its image runs as
//! part of the hook.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use openshell_core::proto::compute::v1::DriverSandbox;
use openshell_driver_vm::{
    BackendFeature, ExtensionCapabilities, ExtensionDescriptor, GuestInitDropin, GuestShare,
    LaunchPlan, LifecycleError, LifecycleExtension, LifecycleResult, VmBackend,
};
use sha2::{Digest, Sha256};

/// Where the operator installs the engine bundle on the runner.
pub const ASSETS: &str = "/opt/playlet/container-engine";

const NAME: &str = "playlet-container-engine";
const SHARE: &str = "playlet-engine";
const DROPIN: &str = "50-playlet-container-engine";
const TEMPLATE: &str = include_str!("engine-init.sh");

#[derive(Debug)]
pub struct ContainerEngine {
    assets: PathBuf,
}

impl ContainerEngine {
    pub fn new(assets: impl Into<PathBuf>) -> Self {
        Self {
            assets: assets.into(),
        }
    }

    fn boot_hook(&self) -> LifecycleResult<(GuestShare, GuestInitDropin)> {
        let entry = self.assets.join("start-engine");
        let script = std::fs::read(&entry).map_err(|error| {
            LifecycleError::new(format!(
                "container engine bundle is not installed at {}: {error}",
                entry.display()
            ))
        })?;
        let share = GuestShare::new(SHARE, &self.assets);
        let hook = render(&share.tag(), &hex_sha256(&script));
        Ok((share, GuestInitDropin::new(DROPIN, hook)))
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

fn render(tag: &str, sha256: &str) -> String {
    TEMPLATE.replace("@TAG@", tag).replace("@SHA256@", sha256)
}

#[tonic::async_trait]
impl LifecycleExtension for ContainerEngine {
    fn name(&self) -> &str {
        NAME
    }

    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor {
            name: NAME.to_string(),
            provides: ExtensionCapabilities {
                guest_init_dropins: vec![DROPIN.to_string()],
                ..ExtensionCapabilities::default()
            },
            // Guest shares are libkrun-only, so GPU (QEMU) launches fail closed.
            required_backends: vec![VmBackend::Libkrun],
            required_backend_features: vec![BackendFeature::GuestInitDropins],
        }
    }

    async fn configure_launch(
        &self,
        _sandbox: &DriverSandbox,
        _state_dir: &Path,
        plan: &mut LaunchPlan,
    ) -> LifecycleResult<()> {
        let (share, hook) = self.boot_hook()?;
        plan.guest_shares.push(share);
        plan.guest_init_dropins.push(hook);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> LaunchPlan {
        LaunchPlan {
            backend: VmBackend::Libkrun,
            vcpus: 2,
            mem_mib: 2048,
            required_backends: Vec::new(),
            required_backend_features: Vec::new(),
            kernel_profile: None,
            kernel_image: None,
            gpu_bdf: None,
            vsock_cid: None,
            guest_init_dropins: Vec::new(),
            guest_shares: Vec::new(),
            env: Vec::new(),
        }
    }

    #[tokio::test]
    async fn every_launch_gets_the_bundle_share_and_a_pinned_boot_hook() {
        let assets = tempfile::tempdir().unwrap();
        std::fs::write(assets.path().join("start-engine"), b"#!/bin/sh\n").unwrap();
        let mut plan = plan();
        ContainerEngine::new(assets.path())
            .configure_launch(&DriverSandbox::default(), Path::new("/state"), &mut plan)
            .await
            .unwrap();

        assert_eq!(plan.guest_shares, [GuestShare::new(SHARE, assets.path())]);
        let [hook] = plan.guest_init_dropins.as_slice() else {
            panic!("expected one boot hook");
        };
        assert_eq!(hook.name, DROPIN);
        let script = String::from_utf8(hook.contents.clone()).unwrap();
        // sha256 of "#!/bin/sh\n"
        let digest = "a8076d3d28d21e02012b20eaf7dbf75409a6277134439025f282e368e3305abf";
        assert!(script.contains(&format!("\"{digest}\"")), "{script}");
        assert!(script.contains("\"osext-playlet-engine\""), "{script}");
        assert!(!script.contains('@'), "unrendered placeholder: {script}");
        assert!(script.contains("-o ro,nosuid,nodev"));
    }

    #[tokio::test]
    async fn a_missing_bundle_rejects_the_launch() {
        let assets = tempfile::tempdir().unwrap();
        let err = ContainerEngine::new(assets.path())
            .configure_launch(&DriverSandbox::default(), Path::new("/state"), &mut plan())
            .await
            .unwrap_err();
        assert!(err.message().contains("not installed"), "{}", err.message());
    }

    #[test]
    fn the_descriptor_passes_registry_validation() {
        let registry =
            openshell_driver_vm::LifecycleExtensionRegistry::with(vec![std::sync::Arc::new(
                ContainerEngine::new(ASSETS),
            )]);
        registry.validate().unwrap();
    }
}
