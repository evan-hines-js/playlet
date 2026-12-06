# Playlet

Playlet runs a finite task in an OpenShell sandbox. A trusted host selects a service from an operator-owned profile. The profile supplies the executable, image or template, policy and providers. The caller supplies a task ID and JSON input. Playlet checks admission on each invocation, emits lifecycle progress, returns a typed report and requests sandbox deletion.

## Run with libkrun

Playlet includes the OpenShell VM driver as an optional Git submodule pinned to OpenShell v0.1.11. The driver boots each sandbox in a libkrun microVM. Use an existing OpenShell gateway or start the included development runtime on a Linux host with KVM or a Mac with Hypervisor.framework.

With the OpenShell CLI, `mise`, and the upstream build prerequisites installed, run the following from the Playlet checkout. The first run fetches the submodule, stages libkrun and its guest kernel, builds the gateway and selects `playlet-vm` as the active CLI gateway. Leave that terminal running. [VM driver prerequisites](https://github.com/NVIDIA/OpenShell/blob/2b03ec2d43c574ebe8df85426ddb7ceb98fc50c2/crates/openshell-driver-vm/README.md#prerequisites)

```sh
make vm
```

In another terminal, use `jq` and the Rust toolchain in `rust-toolchain.toml` to check the driver and run a real echo task. The check succeeds when the sandbox returns the expected input and Playlet receives the deletion acknowledgement.

```sh
OPENSHELL_GATEWAY=playlet-vm make check-vm
```

## Run a service

Install the Rust toolchain in `rust-toolchain.toml` and configure the OpenShell CLI to reach your gateway. The example runs `/bin/cat` from a digest-pinned Ubuntu image with an empty network policy. Your gateway needs access to that image. To use an existing gateway template instead, set `source` to `{"template":"your-template"}` in `examples/echo.json`.

```sh
printf '%s\n' '{"message":"hello"}' | cargo run --locked --example run -- examples/echo.json demo echo task-1
```

The command receives `{"task_id":"task-1","input":{"message":"hello"}}` on stdin. The example collects its stdout in `outputs.result`. For a service configured with `"output":"report"`, the executable writes a JSON report such as `{"status":"success","outputs":{"document":"receipt.pdf"}}`. Lifecycle messages go to stderr. The example exits unsuccessfully on admission, execution or task-report failure.

For an embedded host, construct `playlet::Executor` from a `Governance` profile, timeout and path to OpenShell. Call `execute(service, task_id, &input, progress_callback)`. A cancelled or timed-out caller may have already produced external effects. Playlet initiates cleanup and reports uncertain outcomes when execution or deletion could not be confirmed. Reconcile effects by task ID before retrying.

### Running a customer image

A host that accepts OCI images can register an immutable image digest and select the command, arguments, environment and working directory for that version. Configure its sandbox profile with `"source":"registered_image"`, a service entry that runs `/playlet-task` and a read-only filesystem policy for that executable and the image's application paths. Call `Executor::with_image` with the registered digest and application paths, then pass the launcher's input to `execute`.

For example, a host running an invoice checker would assemble this input from its registration and the current workflow step.

```json
{
  "handle": "invoice-check@1",
  "task": {
    "image": "<registered repository and digest>",
    "command": ["/app/check-invoice"],
    "env": [],
    "workdir": "/app"
  },
  "variables": {"invoice_id": "inv-42"}
}
```

The customer executable receives the JSON in `variables` on stdin. Its exit code, stdout and stderr appear in the report. Keep registration and executable selection in the trusted host when callers may supply workflow input. The host decides where to persist the report and how to resume the workflow.

This path uses `crane` to export a Linux amd64 filesystem. Build `tools/image-rootfs.go` for the host and `guest/task.go` as a static Linux amd64 binary. Set `PLAYLET_ROOTFS_TOOL`, `PLAYLET_GUEST_LAUNCHER` and optionally `PLAYLET_CRANE` to their installed paths.

## Future Kubernetes CRI support

Playlet currently runs finite tasks. A future Kubernetes Container Runtime Interface (CRI) implementation could reuse its OpenShell policy checks, image preparation and sandbox lifecycle. For kubelet to use Playlet as a runtime, it would also need CRI runtime and image services, durable pod and container state, and support for logs, exec, attach and port forwarding.

## Verification

Run `make check` to check formatting, lint the Rust code and run the executor and filesystem helper tests.

Licensed under [Apache-2.0](LICENSE).
