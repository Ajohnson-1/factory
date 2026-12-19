# Host rule: nothing is installed on the host; every cargo invocation runs in
# a container with the workspace mounted and named volumes for caches.
DOCKER ?= docker
# Gates run in the agent runner image, not rust:1-slim: the crate tests need
# git (rust:1-slim-bookworm ships none — T3 recon), and the runner carries
# cargo too. ENTRYPOINT is omp there, hence --entrypoint cargo.
RUST_IMAGE ?= factory-runner-rust:local
TARGET_VOL ?= factory-cargo-target
REGISTRY_VOL ?= factory-cargo-registry

# Run as the host user: the workspace is mounted rw, and `cargo fmt` REWRITES
# files — as root (the image default) every reformatted file lands root:root
# on the host and breaks host-side edits (the 2026-12-18 foreman-session
# incident: the gates kept re-rooting the tree; the journal script already
# pins -u the same way). The cargo cache volumes are chowned to the host uid
# once (a root `docker run` does it without host root).
CARGO := $(DOCKER) run --rm \
	-u $(shell id -u):$(shell id -g) \
	-e HOME=/tmp \
	-v $(CURDIR):/w -w /w \
	-v $(TARGET_VOL):/w/target \
	-v $(REGISTRY_VOL):/usr/local/cargo/registry \
	--entrypoint cargo $(RUST_IMAGE)

.PHONY: build test clippy fmt image release-bin runner daemon cli daemon-logs foreman foreman-logs egress-smoke judge eval sync-trilium foreman-journal

# M5 operator-side LLM judge: score an exported laya dataset through the live
# OpenJev decision model (omlx /v1/systemone on 192.168.0.7:8088 — a host
# fact, see docs/onboarding/discordmod.md). One-shot python3 in the runner
# image (python3 present — egress-smoke above), repo mounted path-identically,
# host network so the LAN model server is reachable. Scoring is informational,
# never gating. The bearer key rides OPENJEV_API_KEY; when unset the judge
# falls back to PROVIDER_SUSHI_API_KEY in /opt/discordmod/.env (the same omlx
# server serves both), so that file is mounted read-only when present.
# ARGS='<file>.jsonl [--confidence-threshold F] [--post-hoc --weights q,p,r]';
# bare `make judge` judges the newest eval/laya-*.jsonl export if present.
LAST_LAYA_EXPORT := $(shell ls -t eval/laya-*.jsonl 2>/dev/null | head -n1)
judge:
	@if [ -z "$(ARGS)$(LAST_LAYA_EXPORT)" ]; then \
		echo 'judge: no dataset; pass ARGS=<file>.jsonl or export one to eval/laya-*.jsonl' >&2; exit 1; fi
	$(DOCKER) run --rm --network=host \
		-v $(CURDIR):$(CURDIR) -w $(CURDIR) \
		$(if $(wildcard /opt/discordmod/.env),-v /opt/discordmod/.env:/opt/discordmod/.env:ro,) \
		-e OPENJEV_BASE_URL=$${OPENJEV_BASE_URL:-} \
		-e OPENJEV_API_KEY=$${OPENJEV_API_KEY:-} \
		--entrypoint python3 $(RUST_IMAGE) \
		scripts/judge_openjev.py $(if $(ARGS),$(ARGS),$(LAST_LAYA_EXPORT))

# M5 S4 standing capacity (cybernetic plan A5): the scheduled eval scan.
# Three modes, one entry: fixtures (GitHub API-shape canaries, offline),
# env (toolchain/config drift, no network), cases (eval/cases.jsonl verdict
# cards through the live OpenJev judge — detects the JUDGE drifting, not the
# code). One-shot python3 in the runner image (python3 present — egress-smoke
# above), repo mounted path-identically, host network so the LAN model server
# (cases) is reached, docker socket passed through for the env mode's image
# probe — inside the runner image there is no docker CLI so that probe SKIPs
# with a note, which is honest: the scan is already running inside the image
# it probes, so `docker run` failing on a missing image gates it upstream.
# Any FAIL exits nonzero; compose.yaml's factory-eval service keeps it weekly
# (docs/drills.md).
# The judge key rides OPENJEV_API_KEY with the same /opt/discordmod/.env
# fallback as `judge` (mounted read-only when present).
eval:
	$(DOCKER) run --rm --network=host \
		-v $(CURDIR):$(CURDIR) -w $(CURDIR) \
		-v /var/run/docker.sock:/var/run/docker.sock \
		$(if $(wildcard /opt/discordmod/.env),-v /opt/discordmod/.env:/opt/discordmod/.env:ro,) \
		-e OPENJEV_BASE_URL=$${OPENJEV_BASE_URL:-} \
		-e OPENJEV_API_KEY=$${OPENJEV_API_KEY:-} \
		--entrypoint python3 $(RUST_IMAGE) \
		scripts/run_eval.py all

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

# Agent runner for Node.js repos (discord-bot): node 22 + git + the omp agent
# binary, same staged-build shape as `runner`. The repo gates (`npm ci`,
# `npm test`) run inside it; npm registry egress rides the repo's
# `registries` allowlist (registry.npmjs.org).
runner-node:
	cp $(HOME)/.local/bin/omp images/runner-node/.omp-binary
	$(DOCKER) build -t factory-runner-node:local images/runner-node
	rm images/runner-node/.omp-binary

# The daemon: same compose service the host runs in production (sibling task
# launches through the mounted socket; DB on the shared factory-home volume).
daemon: image
	mkdir -p $(HOME)/factory-worktrees /mnt/coldStorage/factory-traces
	docker compose up -d factory

daemon-logs:
	docker compose logs -f factory

# The foreman (15A): watch-only supervisor beside the daemon — shares the
# DB volume, holds no task leases. P0 needs no docker.sock; P1 diagnosis
# launches add the socket mount in compose.yaml.
foreman: image
	docker compose up -d factory-foreman

foreman-logs:
	docker compose logs -f factory-foreman

# M4 exit-run helper: launch a container on factory-task-net behind the
# FACTORY-Egress chain and print what a task agent can see — forbidden host
# paths, the scrubbed env, and reachability of policy vs non-policy egress.
# Same image and network a real task uses; takes a probe script path.
egress-smoke:
	$(DOCKER) run --rm --network factory-task-net \
		-v $(HOME)/factory-worktrees:/home/factory/factory-worktrees:ro \
		-v $(abspath $(PROBE)):/probe.py:ro \
		--entrypoint python3 factory-runner-rust:local -u /probe.py

# One-shot CLI against the daemon's shared SQLite volume (identical mounts to
# the daemon service, so every command reads the same event log);
# ARGS='run "fix X" --repo discordmod' | 'status' | 'approve N' | 'stop [--force]' | ...
# GITHUB_TOKEN exported on the host (PR creation). Mounts are PATH-IDENTICAL
# because task containers are siblings: the daemon resolves their -v sources
# on the HOST, so every path a launch passes through must exist verbatim here
# too. Only secrets the daemon itself reads (deploy key, GitHub token) hide
# behind /run/secrets, never mounted into a task container (11A §2).
cli: image
	mkdir -p $(HOME)/factory-worktrees /mnt/coldStorage/factory-traces
	docker compose run --rm -e GITHUB_TOKEN factory $(ARGS)

# Trilium upkeep (replaces the retired Obsidian sync-vault/push-vault,
# 2026-12-11): Trilium at http://192.168.0.172:8080 is the memory/notes
# backend. `sync-trilium` mirrors (scripts/sync_trilium.py, edit-safe:
# notes edited in Trilium are skipped and reported, never clobbered)
# repo docs -> `factory-docs/` and the host omp `local`-backend memory
# artifacts (~/.omp/agent/memories) -> `omp-memory/`. Repo docs stay
# canonical in git; session notes/plans canonical in Trilium's `notes/`
# tree are written there directly (MCP), not synced from disk. Host
# network (the sync script talks ETAPI to the LAN Trilium); the token
# rides the ro host mcp.json mount, never env.
# The upkeep loop after a docs- or memory-affecting change: `make sync-trilium`.
sync-trilium:
	$(DOCKER) run --rm --network=host -u $(shell id -u):$(shell id -g) \
		-v $(CURDIR):$(CURDIR) -w $(CURDIR) \
		-v $(HOME)/.omp/agent/mcp.json:$(HOME)/.omp/agent/mcp.json:ro \
		-v $(HOME)/.omp/agent/memories:$(HOME)/.omp/agent/memories:ro \
		--entrypoint python3 $(RUST_IMAGE) \
		scripts/sync_trilium.py

# Foreman journal mirror (15A §9): one Trilium note per foreman episode
# under `notes/factory/foreman/` (scripts/foreman_journal.py). The DB is
# canonical — the script rewrites its notes from the DB on every run
# (update-always; the journal is a pure mirror, unlike sync-trilium's
# edit-safe skip). The factory DB lives on the factory-home volume (the
# daemon + foreman services mount it at /var/lib/factory), so the one-shot
# runs in the runner image with that volume mounted read-only at the same
# path — same host-network + mcp.json-token shape as sync-trilium.
# Advisory: a Trilium outage exits non-zero and blocks nothing; run after
# episode closes or on schedule.
foreman-journal:
	$(DOCKER) run --rm --network=host -u $(shell id -u):$(shell id -g) \
		-v $(CURDIR):$(CURDIR) -w $(CURDIR) \
		-v factory_factory-home:/var/lib/factory:ro \
		-v $(HOME)/.omp/agent/mcp.json:$(HOME)/.omp/agent/mcp.json:ro \
		--entrypoint python3 $(RUST_IMAGE) \
		scripts/foreman_journal.py
