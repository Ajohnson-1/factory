# Host rule: nothing is installed on the host; every cargo invocation runs in
# a container with the workspace mounted and named volumes for caches.
DOCKER ?= docker
# Gates run in the agent runner image, not rust:1-slim: the crate tests need
# git (rust:1-slim-bookworm ships none — T3 recon), and the runner carries
# cargo too. ENTRYPOINT is omp there, hence --entrypoint cargo.
RUST_IMAGE ?= factory-runner-rust:local
TARGET_VOL ?= factory-cargo-target
REGISTRY_VOL ?= factory-cargo-registry

CARGO := $(DOCKER) run --rm \
	-v $(CURDIR):/w -w /w \
	-v $(TARGET_VOL):/w/target \
	-v $(REGISTRY_VOL):/usr/local/cargo/registry \
	--entrypoint cargo $(RUST_IMAGE)

.PHONY: build test clippy fmt image release-bin runner daemon cli daemon-logs

build:
	$(CARGO) build --workspace

test:
	$(CARGO) test --workspace

clippy:
	$(CARGO) clippy --workspace --all-targets -- -Dwarnings

fmt:
	$(CARGO) fmt --all

# factory daemon + cli image: the release binary is built in-container into
# the shared target volume (same recipe as every other gate), copied out,
# and baked into a runtime-only image — no multi-GB build stage layer per
# rebuild on a finite host disk.
image: release-bin
	$(DOCKER) build -t factory:local .

release-bin:
	$(CARGO) build --release --workspace
	mkdir -p .docker-bin
	$(DOCKER) run --rm -v $(TARGET_VOL):/t --entrypoint sh $(RUST_IMAGE) -c 'cat /t/release/factory' > .docker-bin/factory
	chmod +x .docker-bin/factory

# agent runner for Rust repos; stages the omp binary from the host copy
runner:
	cp $(HOME)/.local/bin/omp images/runner-rust/.omp-binary
	$(DOCKER) build -t factory-runner-rust:local images/runner-rust
	rm images/runner-rust/.omp-binary

# The daemon: same compose service the host runs in production (sibling task
# launches through the mounted socket; DB on the shared factory-home volume).
daemon: image
	mkdir -p $(HOME)/factory-worktrees $(HOME)/factory-traces
	docker compose up -d factory

daemon-logs:
	docker compose logs -f factory

# One-shot CLI against the daemon's shared SQLite volume (identical mounts to
# the daemon service, so every command reads the same event log);
# ARGS='run "fix X" --repo discordmod' | 'status' | 'approve N' | 'stop [--force]' | ...
# GITHUB_TOKEN exported on the host (PR creation). Mounts are PATH-IDENTICAL
# because task containers are siblings: the daemon resolves their -v sources
# on the HOST, so every path a launch passes through must exist verbatim here
# too. Only secrets the daemon itself reads (deploy key, GitHub token) hide
# behind /run/secrets, never mounted into a task container (11A §2).
cli: image
	mkdir -p $(HOME)/factory-worktrees $(HOME)/factory-traces
	docker compose run --rm -e GITHUB_TOKEN factory $(ARGS)
