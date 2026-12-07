# OpenShell VM driver: lifecycle extension support

Baseline: the `runtime/openshell` submodule revision
(`2b03ec2d43c574ebe8df85426ddb7ceb98fc50c2`). The patches are licensed under
OpenShell's Apache-2.0 license and have not been submitted upstream. Both are
generic. Nothing in them refers to Playlet.

`runtime/vm-driver/stage` exports the baseline with `git archive`, applies the
numbered patches in order, and places the Playlet VM driver crate beside the
result. The submodule itself is never modified. A patch that no longer applies
fails the stage, and `make check-vm-driver` runs it on every check.

## 0001 Let lifecycle extensions attach read-only guest shares

Guest init drop-ins are written into the sandbox overlay, so they cannot
carry a large payload such as a container engine and its offline images. The
only other way into the guest was a sandbox `driver_config` bind mount. That
requires `enable_bind_mounts`, lets any profile with driver configuration
mount host paths, and mounts the share into the workload root.

`LaunchPlan::guest_shares` lets extension code compiled into the driver
attach a host directory read-only as virtiofs tag `osext-<name>`. The share
is not written to the guest mount manifest, so only the extension's own
drop-ins can mount it, before the workload starts. The driver checks the
shares after both extension hooks run:

- libkrun only
- unique names that follow the extension name rules
- an absolute, existing, real directory
- the per-VM virtiofs device limit, shared with sandbox mounts

The sandbox mount source checks move into one helper with unchanged messages.

## 0002 Let an embedding binary serve the driver with its own extensions

`VmDriver::new_with_extensions` was public, but the gateway-facing `serve`
entry point lived in the binary and always passed an empty registry. An
embedder had to copy `serve.rs` and `listener.rs`.

Both modules move into the library. `serve::dispatch_with(ServeOptions)`
takes the extension registry and an optional VM launcher, for an embedder
that does not handle the internal launcher arguments itself. The stock binary
calls `serve::dispatch()` and behaves as before.

## Verification

- New unit tests cover share validation (names, duplicates, sources,
  symlinks, the device limit, the backend) and the launcher argument.
- The full `openshell-driver-vm` suite passes on Linux. On macOS, six ext4
  image tests fail identically on the unpatched baseline because `mke2fs` is
  not installed.
- `clippy --all-targets -D warnings` is clean.

Results from the Playlet runner are recorded in
`runtime/container-engine/HANDOFF.md`.
