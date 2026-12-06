# Playlet

Playlet runs a finite task in an OpenShell sandbox. A trusted host selects a service from an operator-owned profile. The profile supplies the executable, image or template, policy and providers. The caller supplies a task ID and JSON input. Playlet checks admission on each invocation, emits lifecycle progress, returns a typed report and requests sandbox deletion.

## Run a service

Install the Rust toolchain in `rust-toolchain.toml` and configure the OpenShell CLI to reach your gateway. The example selects a gateway template named `default` containing `/bin/cat`. Set `source.template` in the example to the corresponding template on your gateway.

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

## Workflow engines

The core builds independently of Hackman, Niro and Pledge. The [Niro adapter](adapters/niro) binds service-node variables, implements Niro's worker interface, and maps a sandbox result to the engine's completion, refusal, failure or uncertain outcome. To build the adapter, put the Pledge checkout next to Playlet at `../pledge` using the revision in `adapters/niro/pledge.rev`. A [workflow](examples/document-review.bpmn) and [integration test](adapters/niro/tests/mixed_workflow.rs) exercise a sandboxed task alongside native and human steps.

This repository exposes a task executor. A Kubernetes CRI endpoint would also need pod and container lifecycle operations, image service, streaming endpoints, and kubelet integration. The earlier node-runtime prototype lives in the source project's history at `a04fe05`.

## Verification

`make check` exercises the standalone library and the filesystem helper. `make check-niro` exercises the workflow adapter with the Pledge checkout present.

Licensed under [Apache-2.0](LICENSE).
