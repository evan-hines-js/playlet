# Playlet

Playlet runs a finite task in an OpenShell sandbox. A trusted host selects a service from an operator-owned profile. The profile supplies the executable, image or template, policy and providers. The caller supplies a task ID and JSON input. Playlet admits the configured service before provisioning, emits lifecycle progress, returns a typed report and requests sandbox deletion.

## Run with libkrun

Playlet includes the OpenShell VM driver from the OpenShell source in the `runtime/openshell` Git submodule, the one place its version is set. The driver boots each sandbox in a libkrun microVM. Use an existing OpenShell gateway or start the included development runtime on a Linux host with KVM or a Mac with Hypervisor.framework.

With the OpenShell CLI, `mise`, and the upstream build prerequisites installed, run the following from the Playlet checkout. It fetches the submodule, stages libkrun and its guest kernel, builds the gateway and selects `playlet-vm` as the active CLI gateway. Leave that terminal running. [VM driver prerequisites](runtime/openshell/crates/openshell-driver-vm/README.md#prerequisites)

```sh
make vm
```

In another terminal, use `jq` and the Rust toolchain in `rust-toolchain.toml` to check the driver and run a real echo task. The check succeeds when the sandbox returns the expected input and Playlet receives the deletion acknowledgement.

```sh
OPENSHELL_GATEWAY=playlet-vm make check-vm
```

## Run a service

Clone Playlet with `git clone --recurse-submodules`, install the Rust toolchain in `rust-toolchain.toml` and configure the OpenShell CLI to reach your gateway. The example runs `/bin/cat` from a digest-pinned Ubuntu image with an empty network policy. Your gateway needs access to that image. To use an existing gateway template instead, set `source` to `{"template":"your-template"}` in `examples/echo.json`.

```sh
export OPENSHELL_GATEWAY_ENDPOINT=https://gateway.example.com
export OPENSHELL_WORKSPACE=default
printf '%s\n' '{"message":"hello"}' | cargo run --locked --example run -- examples/echo.json demo echo task-1
```

The command receives `{"task_id":"task-1","input":{"message":"hello"}}` on stdin. The example collects its stdout in `outputs.result`. For a service configured with `"output":"report"`, the executable writes a JSON report such as `{"status":"success","outputs":{"document":"receipt.pdf"}}`. Lifecycle messages go to stderr. The example exits unsuccessfully on admission, execution or task-report failure.

## Use Playlet in an app

The [example app](examples/app/src/main.rs) takes a request ID and a message. At startup it loads the operator's profile and creates an `Executor`. Its request handler calls `executor.attempt().execute` with the selected service, request ID and `Invocation::Service(&input)`, checks the task report, then reads the echoed message from the service output. Run it against your configured gateway from the checkout.

```sh
cargo run --locked -p playlet-example-app -- request-42 "Hello from my app"
```

The app prints `Hello from my app` on stdout. Sandbox lifecycle events go to stderr. The [app manifest](examples/app/Cargo.toml) shows how to depend on the library by path. To consume the repository from another Rust project, run `cargo add playlet --git https://github.com/evan-hines-js/playlet.git` in that project.

Reuse the executor across requests. A cancelled or timed-out request may already have produced external effects. Reconcile uncertain outcomes by task ID before retrying.

When commands need a shared workspace, use `attempt.with_service`. The operator profile fixes the service and sandbox policy for that session. The host sends one input at a time and chooses the next call after inspecting the report. Each call takes a timeout bounded by the remaining sandbox lifetime.

```rust
let reports = executor.attempt().with_service("echo", "batch-42", |_| {}, |session| async move {
    let timeout = std::num::NonZeroU32::new(5).unwrap();
    let first = session.execute("first", &serde_json::json!("one"), timeout).await?;
    let second = session.execute("second", &serde_json::json!("two"), timeout).await?;
    Ok((first.report, second.report))
}).await?;
```

The callback owns its `ServiceSession`. Clones share the session, so concurrent commands can run from separate tasks. The session closes when the callback returns: a handle kept past that point refuses to dispatch, and a command still running makes the outcome unconfirmed.

On a command timeout, Playlet signals the foreground command over its authenticated OpenShell supervisor channel. A confirmed stop returns `RunError::CommandTimedOut` and leaves the workspace available to the host. If command dispatch loses its terminal reply, the session refuses subsequent calls. Returning from the callback, cancelling it, reaching the session deadline, or panicking triggers the same cleanup path. A different policy requires a new admission and sandbox.

For recovery after a host restart, call `Executor::attempt()` and persist its `sandbox_id()` with the task ID before calling `Attempt::execute`. If the host loses the reply, it can deserialize the `SandboxId` and call `Executor::request_deletion` against the same gateway and workspace. The serialized handle includes both. The executor checks them before issuing a deletion request. A successful deletion request hands cleanup to OpenShell. The host still owns reconciliation of the workload’s external effects.

`ExecutionError::Cleanup` carries the sandbox ID and the original execution outcome. If the script finished and the gateway lost the deletion reply, the host can recover the validated report and any checkpoint, then retry deletion independently. Progress callbacks run on a separate worker in delivery order. A slow observer can miss updates when the 64-message queue fills, and callbacks can finish after the invocation returns.

## Running a customer image

Configure an operator profile with `"source":"registered_image"`, a service that runs `/playlet-task` without arguments, and a filesystem policy granting the launcher and application paths they need. Binding a command selects the image digest. The profile owns all filesystem grants.

Deserialize an `ImageCommand` from the host's trusted registration. For example, this registration runs an invoice checker from its application directory. Replace the example digest with the digest of the published image.

```json
{
  "handle": "invoice-check@1",
  "image": "registry.example/invoices@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "program": "/app/check-invoice",
  "args": [],
  "env": {},
  "workdir": "/app"
}
```

Pass the validated registration and the caller's variables as separate arguments within the invocation.

```rust
let variables = serde_json::json!({"invoice_id": "inv-42"});
let invocation = playlet::Invocation::Image {
    command: &registration,
    variables: Some(&variables),
    workspace: playlet::Workspace::default(),
    progress: playlet::WorkloadProgress::Forwarded,
};
let output = executor.attempt().execute("check", "task-42", invocation, observe).await?;
```

The executable receives only the serialized variables on stdin. Omitting variables gives it empty stdin. Its exit code, stdout, stderr, image digest and registration handle appear in the report. With progress forwarded the launcher sets `PLAYLET_PROGRESS_FD=3`. A newline-terminated message of up to 4 KiB on that descriptor reaches the callback with a `Workload progress ` prefix. The launcher bounds progress to 384 KiB per invocation. Use the profile's OpenShell providers for supported credentials.

Install Go and `crane` on the host, then build and select the two helpers from this checkout. The archive writer runs on the host. The Rust guest launcher is a static Linux amd64 executable.

```sh
rustup target add x86_64-unknown-linux-musl
make image-tools
export PLAYLET_ROOTFS_TOOL="$PWD/target/playlet-tools/playlet-image-rootfs"
export PLAYLET_GUEST_LAUNCHER="$PWD/target/playlet-tools/playlet-task"
```

Playlet finds `crane` on `PATH`. Set `PLAYLET_CRANE` to select another installation.

## Choose the isolation

A profile's `isolation` names the boundary between its sandboxes and their host: `vm` (the default) or `container`.

```json
{"sandbox": {"policy": {"version": 1}, "isolation": "container", "source": {"image": "registry.example/agent@sha256:..."}}}
```

The gateway's compute driver provides the boundary, one driver per gateway. `vm` needs the VM driver: each sandbox boots its own libkrun micro-VM with its own guest kernel, so the gateway host needs KVM (bare metal, or a VM with nested virtualization). `container` needs the Kubernetes, Docker or Podman driver: each sandbox runs as containers on the host's kernel. Before it creates a sandbox, Playlet asks the gateway for its driver (`openshell gateway info`) and refuses one that provides another isolation, or an extension driver.

Both run the same OpenShell sandbox runtime inside the boundary, which applies the profile's Landlock filesystem rules and seccomp filters and brokers every socket, and the same supervisor, which authorizes each connection against the profile's network policy by endpoint, method, path and binary. The isolation chooses the gateway, never the policy or the `openshell sandbox create` arguments. What `container` gives up is the kernel: a kernel flaw reachable through the syscalls the workload may make reaches the host and its other containers, where in a VM it reaches only the guest.

A rootfs archive source and the private container engine need the VM driver, so a `container` profile refuses them. A policy can require a boundary like any other field, for example `"requires": {"/isolation": "vm"}`.

## Run Docker inside a job

A profile can give each sandbox its own Docker engine. Set `"container_engine": "docker"` in the profile's sandbox settings:

```json
{"sandbox": {"policy": {"version": 1}, "container_engine": "docker"}}
```

Every VM then boots a private, offline Docker daemon inside gVisor, before the workload starts. The workload gets `DOCKER_HOST` and `RUNNER_TEMP`, and read-write access to `/sandbox` and the engine's socket and temp directories. Playlet rejects profiles that override those variables or narrow those paths. Containers share the job workspace, can use private networks and service DNS, and see nothing from the host. Nothing is bind-mounted from the host. The engine bundle and the Playlet VM driver are installed by the operator. [Engine design and installation](runtime/container-engine/README.md)

The engine adds about 40 seconds to each sandbox start, since a fresh daemon boots in every VM. The other sandbox settings are typed as well. `create_retry` is `"disabled"` or `{"timeout_seconds": n}`, `approval_mode` is `"manual"` or `"auto"`, and `gpu` must be positive. Values outside those types do not parse.

## Execution boundary

One invocation runs one admitted service. An agent such as Claude Code or OpenCode can be that service. The trusted host owns the conversation, task identity, retry decisions and durable workspace storage. Playlet owns admission, sandbox execution, bounded progress and output, the terminal report and the deletion request.

The serialized admission receipt contains the worker profile, rule decisions and their earliest expiry. Operator interfaces can call `Executor::policy_preview()` to display the profile labels, matching rule names and fields, and base OpenShell policy. The preview omits environment values, task arguments and driver configuration.

Playlet computes an absolute UTC cutoff from the host timeout, invocation constraints and policy waiver expiry. Direct service images need GNU `/bin/date`, `/usr/bin/timeout`, `/bin/sleep` and `/bin/sh`. The sandbox keepalive uses that cutoff. The host also bounds each service command by the remaining lifetime and checks the supervisor host key against the fingerprint published by the gateway. The image launcher arms its own process-group watchdog before waiting for input, including in images without a shell. Host and worker clocks must be synchronized. Process-group deadlines cover cooperating workloads. A process that leaves the group or interferes with its watchdog requires an isolation-boundary deadline. OpenShell does not provide a portable deadline for reclaiming every sandbox resource after loss of the gateway.

For Kubernetes deployments, set a maximum lifetime on the resource that owns the sandbox. The Agent Sandbox v1.0.3 controller used in the kind test supports an absolute `spec.shutdownTime` and `spec.shutdownPolicy: Delete`. An operator can set these during admission. A Pod's `activeDeadlineSeconds` independently bounds time on the node. A deadline on the calling workflow only bounds the caller. These deployment controls are configured outside the SDK. [Agent Sandbox v1.0.3 schema](https://github.com/kubernetes-sigs/agent-sandbox/releases/download/v1.0.3/sandbox.yaml) · [Kubernetes PodSpec](https://kubernetes.io/docs/reference/kubernetes-api/core/pod-v1/#PodSpec)

For an image invocation, pass an optional `&CheckpointArchive` in `Workspace::restore` and set `Workspace::export` to `WorkspaceExport::Archive` to request a replacement. Archives accept 1 byte through 20 MiB. The guest makes restored bytes available at `/tmp/playlet-restore.tgz` and reads a requested replacement from `/tmp/playlet-checkpoint.tgz`. The host can use `ExecutionOutput::checkpoint` from a completed invocation or from the outcome in a cleanup error. A default workspace starts fresh. Playlet stores no task or checkpoint records.

A job that needs a second image, such as a web server alongside a test runner, can run it with Docker inside its own VM (see [Run Docker inside a job](#run-docker-inside-a-job)). Separate sandboxes get separate VMs and separate instances of localhost, so sharing state across sandboxes needs explicitly managed network and volume sharing. [OpenShell VM driver](runtime/openshell/crates/openshell-driver-vm/README.md)

If Kubernetes becomes a caller, its CRI v1 runtime and image services belong in a separate adapter crate in this repository. That adapter would own kubelet-facing identities, pod semantics, and protocol translation. Add shared workload lifecycle operations to the SDK when a second workload has a concrete consumer and a backend that can enforce its isolation.

## Verification

Run `make check` to build the static guest, check formatting, lint the workspace and run the Rust and Go tests. The admission simulation enumerates pairs of network restrictions on either side of waiver expiry and compares full and worker-scoped governance against the same expected outcome. The gateway simulation exercises the public SDK with the native guest and injects malformed output and lost deletion acknowledgements. Use `make check-vm` with a configured OpenShell gateway for a live VM run.

Run `make check-kind` for the Kubernetes end-to-end test. It creates a disposable kind cluster, installs the pinned OpenShell gateway and Agent Sandbox controller, runs the public SDK echo example, checks the returned task ID and JSON, and verifies that Kubernetes removes the workload pod and Sandbox resources before tearing down the cluster. The same test runs an HTTP probe against a cluster-local service under an allow policy, an empty network policy, and the allow policy again.

The target prints `SKIP` when Lima is unavailable or has no running Docker instance. To configure one, run `limactl start --name=playlet-e2e --mount-none template:docker-rootful`. The test discovers the forwarded Docker socket. Set `PLAYLET_LIMA_INSTANCE` to choose a specific instance. The Linux guest needs Landlock ABI v3 or newer, which OpenShell requires even for best-effort filesystem policies.

Install the host Docker CLI, kind, kubectl, Helm, jq, GNU `timeout`, and the OpenShell CLI of the release `runtime/openshell-release` prints. Set `OPENSHELL_BIN` to select a CLI binary. The first run pulls public images and the controller manifest. The test removes its cluster and keeps the Lima instance running for reuse.

Licensed under [Apache-2.0](LICENSE).
