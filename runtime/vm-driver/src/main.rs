//! The `OpenShell` VM driver that Docker-enabled Playlet runners start.
//!
//! It is the stock driver library with Playlet's container engine extension
//! registered. The gateway starts it from its `driver_dir`. Each VM is still
//! launched by the stock `openshell-driver-vm` binary of the same revision.

mod engine;

use std::path::Path;
use std::sync::Arc;

use openshell_driver_vm::LifecycleExtensionRegistry;
use openshell_driver_vm::serve::{ServeOptions, dispatch_with};

/// The stock driver binary, from the same `OpenShell` revision.
const STOCK_LAUNCHER: &str = "/usr/local/bin/openshell-driver-vm";

#[tokio::main]
async fn main() {
    let launcher = Path::new(STOCK_LAUNCHER);
    // This binary does not handle the internal launcher arguments, so it must
    // not be installed in place of the stock driver it launches VMs with.
    if std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .is_ok_and(|me| launcher.canonicalize().is_ok_and(|stock| stock == me))
    {
        eprintln!("install the Playlet VM driver outside {STOCK_LAUNCHER}");
        std::process::exit(2);
    }
    let options = ServeOptions {
        extensions: LifecycleExtensionRegistry::with(vec![Arc::new(engine::ContainerEngine::new(
            engine::ASSETS,
        ))]),
        launcher_bin: Some(launcher.to_path_buf()),
    };
    if let Some(code) = dispatch_with(options).await {
        std::process::exit(code);
    }
    eprintln!("usage: openshell-driver-vm serve|preflight (started by the OpenShell gateway)");
    std::process::exit(2);
}
