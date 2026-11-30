# Host rule: nothing is installed on the host; every cargo invocation runs in
# a container with the workspace mounted and named volumes for caches.
DOCKER ?= docker
RUST_IMAGE ?= rust:1-slim-bookworm
TARGET_VOL ?= factory-cargo-target
REGISTRY_VOL ?= factory-cargo-registry

CARGO := $(DOCKER) run --rm \
	-v $(CURDIR):/w -w /w \
	-v $(TARGET_VOL):/w/target \
	-v $(REGISTRY_VOL):/usr/local/cargo/registry \
	$(RUST_IMAGE) cargo

.PHONY: build test clippy fmt image runner

build:
	$(CARGO) build --workspace

test:
	$(CARGO) test --workspace

clippy:
	$(CARGO) clippy --workspace --all-targets -- -Dwarnings

fmt:
	$(CARGO) fmt --all

# factory daemon + cli image
image:
	$(DOCKER) build -t factory:local .

# agent runner for Rust repos; stages the omp binary from the host copy
runner:
	cp $(HOME)/.local/bin/omp images/runner-rust/.omp-binary
	$(DOCKER) build -t factory-runner-rust:local images/runner-rust
	rm images/runner-rust/.omp-binary
