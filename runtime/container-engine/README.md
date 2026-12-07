# Private Docker engine for Playlet job VMs

On a Docker-enabled runner, every job VM gets its own offline Docker daemon,
running inside gVisor. Containers can use a private Docker network and service
DNS. The engine shares the job workspace and a runner temp directory with the
workload, and serves Docker on a Unix socket inside the VM. No host Docker
socket is involved. Registry images must be staged as Docker image archives.

## How it fits together

- **Driver.** `runtime/vm-driver` is the stock OpenShell VM driver library
  with one lifecycle extension registered. It is built from the submodule
  revision plus `runtime/patches/openshell` (see that README). The gateway
  starts it from `driver_dir = "/opt/playlet/driver"`. Each VM is still
  launched by the image's stock `/usr/local/bin/openshell-driver-vm`.
- **Bundle.** The operator installs this directory's `start-engine`,
  `engine-config.json`, the engine root filesystem, Docker, gVisor, `jq`,
  image archives and job tools at `/opt/playlet/container-engine`.
- **Boot.** For every launch the extension attaches the bundle read-only as
  virtiofs tag `osext-playlet-engine`, and adds a boot hook carrying the
  SHA-256 of `start-engine` as the driver read it. Guest init runs the hook
  before the workload starts. The hook mounts the bundle read-only on a
  private path, checks the digest and starts the engine. The bundle is never
  mounted into the workload root. Host bind mounts stay disabled.
- **Profile.** A worker profile sets `"container_engine": "docker"`. Playlet then
  adds `DOCKER_HOST=unix:///run/playlet-engine/socket/docker.sock`,
  `RUNNER_TEMP=/run/playlet-engine/tmp`, and read-write access to `/sandbox`,
  `/run/playlet-engine/socket` and `/run/playlet-engine/tmp`. It rejects
  profiles that set those variables to other values or make a shared path
  read-only. Central policies are evaluated against the expanded profile.

A Docker job takes about 40 seconds longer to start than a plain job. Nearly all of it
is this engine booting in each VM: gVisor starts, dockerd comes up, and the image
archives load. The base VM boots in about a second. A prebuilt image store on the
bundle would remove the load step. Measure each phase before changing it.

## Build the gateway image

Packaging targets Linux/amd64. Generate the upstream compressed VM runtime in
the submodule revision (`mise run vm:setup && mise run vm:supervisor`) and set
`OPENSHELL_VM_RUNTIME_COMPRESSED_DIR` to its absolute directory. From the
Playlet root:

```sh
mkdir -p engine-inputs/images engine-inputs/job-tools
runtime/vm-driver/build engine-inputs/openshell-driver-vm
docker buildx build --platform linux/amd64 --load \
    --build-arg GATEWAY_IMAGE="$OPENSHELL_GATEWAY_IMAGE" \
    --build-context engine-inputs=engine-inputs \
    -t playlet-gateway:job-engine-local runtime/container-engine
```

Use the pinned gateway image from the worker deployment. Its stock driver must
come from the same OpenShell revision. Place operator-trusted `docker save`
archives under `engine-inputs/images/`, including each repository tag the job
uses. Place executables that the runner bind-mounts into job containers in
`engine-inputs/job-tools/`. They appear in the daemon's read-only
`/usr/local/bin`. Hackman's job-container runner expects `node20` and
`node24`, matching its guest build. Its Docker conformance cases also need
`alpine:3.20` and `nginx:alpine`.

Set `driver_dir = "/opt/playlet/driver"` in the gateway's
`[openshell.gateway]` table. Do not enable `enable_bind_mounts`.

## Verify

`make check-vm-driver` checks the scripts, applies the patch series to the
pinned revision, and runs the driver crate's lint and tests. In a disposable
job on a Docker-enabled runner, run `runtime/container-engine/smoke-test`. It
checks a shell container, a local Dockerfile build and name-based HTTP access
to an nginx service. Runner results are recorded in `HANDOFF.md`.
