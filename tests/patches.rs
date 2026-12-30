//! Every patch in `runtime/patches/openshell` applies, in order, to the
//! OpenShell release the submodule is at: moving the submodule past what a
//! patch changes fails here, not in the next build of the VM driver.
use std::{fs, path::Path, process::Command};

fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        done.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&done.stderr)
    );
}

#[test]
fn every_patch_applies_to_the_submodules_release() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = root.join("runtime/openshell");
    assert!(
        source.join("Cargo.toml").is_file(),
        "the submodule is not checked out: git submodule update --init"
    );
    let mut patches: Vec<_> = fs::read_dir(root.join("runtime/patches/openshell"))
        .expect("the patches")
        .map(|entry| entry.expect("a patch").path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "patch"))
        .collect();
    patches.sort();
    assert!(!patches.is_empty());

    // A copy of the crates alone: the patches touch nothing else.
    let copy = tempfile::tempdir().expect("a directory");
    let copied = Command::new("cp")
        .arg("-R")
        .arg(source.join("crates"))
        .arg(copy.path())
        .status()
        .expect("cp runs");
    assert!(copied.success());
    // A repository of its own, so git reads no path against this one.
    git(copy.path(), &["init", "-q"]);
    for patch in patches {
        let patch = patch.to_str().expect("a UTF-8 path");
        git(copy.path(), &["apply", "--whitespace=error-all", patch]);
    }
}
