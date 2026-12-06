.DEFAULT_GOAL := check
.PHONY: check check-niro
check:
	cargo fmt --all -- --check
	cargo clippy --locked --all-targets -- -D warnings
	cargo test --locked --all-targets
	go test tools/image-rootfs.go tools/image-rootfs_test.go
check-niro:
	cargo test --locked --manifest-path adapters/niro/Cargo.toml
