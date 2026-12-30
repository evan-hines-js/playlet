.DEFAULT_GOAL := check
.PHONY: check check-vm-driver image-tools guest-launcher vm check-vm check-kind
OPENSHELL_BIN ?= openshell
CARGO_TARGET_DIR ?= target
check: image-tools check-vm-driver
	cargo fmt --all -- --check
	cargo clippy --locked --workspace --all-targets -- -D warnings
	cargo test --locked --workspace --all-targets
	go test tools/image-rootfs.go tools/image-rootfs_test.go

# The VM driver builds against the pinned OpenShell revision plus runtime/patches/openshell.
check-vm-driver:
	shellcheck runtime/openshell-release runtime/vm-driver/stage runtime/vm-driver/build runtime/vm-driver/src/engine-init.sh \
	  runtime/container-engine/start-engine runtime/container-engine/smoke-test
	cd runtime/vm-driver && cargo fmt -- --check
	@stage=$$(mktemp -d) && trap 'rm -rf -- "$$stage"' EXIT && \
	  runtime/vm-driver/stage "$$stage" && \
	  cd "$$stage/vm-driver" && \
	  CARGO_TARGET_DIR="$(abspath $(CARGO_TARGET_DIR))/vm-driver" cargo clippy --locked --all-targets -- -D warnings && \
	  CARGO_TARGET_DIR="$(abspath $(CARGO_TARGET_DIR))/vm-driver" cargo test --locked

# The archive writer runs on the host. The launcher runs inside a Linux amd64 image.
image-tools: guest-launcher
	mkdir -p target/playlet-tools
	go build -trimpath -o target/playlet-tools/playlet-image-rootfs tools/image-rootfs.go

guest-launcher:
	cargo build --locked -p playlet-task --release --target x86_64-unknown-linux-musl --target-dir "$(CARGO_TARGET_DIR)"
	mkdir -p target/playlet-tools
	cp "$(CARGO_TARGET_DIR)/x86_64-unknown-linux-musl/release/playlet-task" target/playlet-tools/playlet-task

# Start the upstream libkrun-backed development gateway in the foreground.
vm:
	git submodule update --init --depth 1 -- runtime/openshell
	cd runtime/openshell && OPENSHELL_VM_GATEWAY_NAME=playlet-vm mise run gateway:vm

check-vm:
	@info=$$("$(OPENSHELL_BIN)" gateway info -o json) && \
	  endpoint=$$(printf '%s\n' "$$info" | jq -er 'select(any(.compute_drivers[]?; .name == "vm" and .capabilities.driver_name == "openshell-driver-vm")) | .server | strings') || { echo "Select an OpenShell gateway with the VM driver" >&2; exit 1; }; \
	  export OPENSHELL_GATEWAY_ENDPOINT="$$endpoint"; \
	  report=$$(printf '%s\n' '{"message":"hello"}' | cargo run --quiet --locked --example run -- examples/echo.json demo echo vm-check) && \
	  printf '%s\n' "$$report" | jq -se 'select(length == 1) | .[0] | select(.status == "success" and (.outputs.result | fromjson) == {"task_id":"vm-check","input":{"message":"hello"}})'

check-kind:
	OPENSHELL_BIN="$(OPENSHELL_BIN)" bash tests/kind-e2e.sh
