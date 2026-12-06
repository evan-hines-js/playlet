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

## Use Playlet in an app

The [example app](examples/app/src/main.rs) takes a request ID and a message. At startup it loads the operator's profile and creates an `Executor`. Its request handler calls `execute` with the selected service, request ID and JSON input, checks the task report, then reads the echoed message from the service output. Run it against your configured gateway from the checkout.

```sh
cargo run --locked -p playlet-example-app -- request-42 "Hello from my app"
```

The app prints `Hello from my app` on stdout. Sandbox lifecycle events go to stderr. The [app manifest](examples/app/Cargo.toml) shows how to depend on the library by path. To consume the repository from another Rust project, run `cargo add playlet --git https://github.com/evan-hines-js/playlet.git` in that project.

Reuse the executor across requests. A cancelled or timed-out request may already have produced external effects. Reconcile uncertain outcomes by task ID before retrying.

For recovery after a host restart, call `Executor::attempt()` and persist its `sandbox_id()` with the task ID, gateway and OpenShell workspace before calling `Attempt::execute`. If the host loses the reply, it can deserialize the `SandboxId` and call `Executor::request_deletion` against the same gateway and workspace. A successful deletion request hands cleanup to OpenShell. The host still owns reconciliation of the workload’s external effects.

`ExecutionError::Cleanup` carries the sandbox ID and the original execution outcome. If the script finished and the gateway lost the deletion reply, the host can recover the validated report and any checkpoint, then retry deletion independently. Progress callbacks run on a separate worker in delivery order. A slow observer can miss updates when the 64-message queue fills, and callbacks can finish after the invocation returns.

## Running a customer image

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

For live progress, set `"progress": true` alongside `handle` in the launcher input. The launcher sets `PLAYLET_PROGRESS_FD=3` for the executable. Write a newline-terminated message under 4 KiB to that descriptor to deliver it to the executor’s progress callback with a `Workload progress ` prefix. The launcher bounds progress to 384 KiB per invocation.

For the bundled image launcher, Playlet checks the image identity, command, working directory and environment entries before fetching the filesystem. `ImageCommand` is the SDK type for the `task` field. Use the profile’s OpenShell providers for supported credentials and keep secret values out of command arguments, labels and progress messages.

The customer executable receives the JSON in `variables` on stdin. Its exit code, stdout and stderr appear in the report. Keep registration and executable selection in the trusted host when callers may supply workflow input. The host decides where to persist the report and how to resume the workflow.

Install Go and `crane` on the host, then build and select the two helpers from this checkout. The archive writer runs on the host. The Rust guest launcher is a static Linux amd64 executable.

```sh
rustup target add x86_64-unknown-linux-musl
make image-tools
export PLAYLET_ROOTFS_TOOL="$PWD/target/playlet-tools/playlet-image-rootfs"
export PLAYLET_GUEST_LAUNCHER="$PWD/target/playlet-tools/playlet-task"
```

Playlet finds `crane` on `PATH`. Set `PLAYLET_CRANE` to select another installation.

## Execution boundary

One invocation runs one admitted service. An agent such as Claude Code or OpenCode can be that service. The trusted host owns the conversation, task identity, retry decisions and durable workspace storage. Playlet owns admission, sandbox execution, bounded progress and output, the terminal report and the deletion request.

For registered images, `Executor::execute_with_workspace` accepts an optional restore archive as borrowed bytes (an empty slice starts fresh). Set `Workspace::capture` to receive the guest’s replacement archive in `ExecutionOutput::checkpoint` on a successful SDK return or in the original outcome carried by a cleanup error. The host decides where to store that value and which future invocation receives it. Ordinary `execute` calls start fresh, including when they reuse the same executor.

A job that needs a second image, such as a web server alongside a test runner, needs independently managed workloads and explicit network and volume sharing. The pinned OpenShell VM driver boots a microVM for each sandbox. Launching two sandboxes gives them separate instances of localhost. A shared-VM implementation would need backend support for multiple workload filesystems and policy enforcement within that VM. [OpenShell VM driver](runtime/openshell/crates/openshell-driver-vm/README.md)

If Kubernetes becomes a caller, its CRI v1 runtime and image services belong in a separate adapter crate in this repository. That adapter would own kubelet-facing identities, pod semantics, and protocol translation. Add shared workload lifecycle operations to the SDK when a second workload has a concrete consumer and a backend that can enforce its isolation.

## Verification

Run `make check` to check formatting, lint the Rust code and run the executor and filesystem helper tests.

Licensed under [Apache-2.0](LICENSE).
