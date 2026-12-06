.DEFAULT_GOAL := check
.PHONY: check check-niro vm check-vm
OPENSHELL_BIN ?= openshell
check:
	cargo fmt --all -- --check
	cargo clippy --locked --all-targets -- -D warnings
	cargo test --locked --all-targets
	go test tools/image-rootfs.go tools/image-rootfs_test.go
check-niro:
	cargo test --locked --manifest-path adapters/niro/Cargo.toml

# Start the upstream libkrun-backed development gateway in the foreground.
vm:
	git submodule update --init --depth 1 -- runtime/openshell
	cd runtime/openshell && OPENSHELL_VM_GATEWAY_NAME=playlet-vm mise run gateway:vm

check-vm:
	@"$(OPENSHELL_BIN)" gateway info -o json | jq -e 'any(.compute_drivers[]?; .name == "vm" and .capabilities.driver_name == "openshell-driver-vm")' >/dev/null || { echo "Select an OpenShell gateway with the VM driver" >&2; exit 1; }
	@report=$$(printf '%s\n' '{"message":"hello"}' | cargo run --quiet --locked --example run -- examples/echo.json demo echo vm-check) && \
	  printf '%s\n' "$$report" | jq -e 'select(.status == "success" and (.outputs.result | fromjson) == {"task_id":"vm-check","input":{"message":"hello"}})'
