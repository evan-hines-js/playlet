//! Every patch in `runtime/patches/openshell` applies, in order, to the
//! OpenShell release the submodule is at: moving the submodule past what a
//! patch changes fails here, not in the next build of the VM driver.
use std::{path::Path, process::Command};

#[test]
fn every_patch_applies_to_the_submodules_release() {
    let stage = Path::new(env!("CARGO_MANIFEST_DIR")).join("runtime/vm-driver/stage");
    let copy = tempfile::tempdir().expect("a directory");
    let done = Command::new(stage)
        .arg(copy.path())
        .output()
        .expect("the stage runs");
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
}
