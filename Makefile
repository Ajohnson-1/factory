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

.PHONY: build test clippy fmt image release-bin runner daemon cli daemon-logs foreman foreman-logs egress-smoke judge eval harvest harvest-build prod-tranche alignment replay replay-harvest sync-trilium foreman-journal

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

# G2 human-alignment loop (scripts/judge_alignment.py): seed machine ground
# truth from outcome_regressions, pack the labeling worksheet + inbox,
# ingest human labels, Cohen's kappa on the double-labeled subset, and the
# deliverable — judge TPR/TNR/precision/recall per question on the held-out
# split (report runs the LIVE judge; pack/ingest/seed/kappa/findings are
# offline). One-shot python3 in the runner image, host network so the LAN
# model server is reached, same key mount as `judge`. The script accepts
# both `<export> <subcommand>` (this target's ARGS style, mirroring `judge`'s
# dataset-first form) and subcommand-first invocation.
# ARGS='<file>.jsonl <pack|ingest|seed|kappa|findings|report> [args...]';
# bare `make alignment` runs `report` on the newest eval/laya-*.jsonl export
# if present.
alignment:
	@if [ -z "$(ARGS)$(LAST_LAYA_EXPORT)" ]; then \
		echo 'alignment: pass ARGS=<file>.jsonl <pack|ingest|seed|kappa|findings|report> [...]' >&2; exit 1; fi
	$(DOCKER) run --rm --network=host \
		-v $(CURDIR):$(CURDIR) -w $(CURDIR) \
		$(if $(wildcard /opt/discordmod/.env),-v /opt/discordmod/.env:/opt/discordmod/.env:ro,) \
		-e OPENJEV_BASE_URL=$${OPENJEV_BASE_URL:-} \
		-e OPENJEV_API_KEY=$${OPENJEV_API_KEY:-} \
		--entrypoint python3 $(RUST_IMAGE) \
		scripts/judge_alignment.py $(if $(ARGS),$(ARGS),$(LAST_LAYA_EXPORT) report)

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
# The env mode's step 6 (gap P2.8) gates agent-readiness degradation:
# `factory:local readiness --check` against the committed eval/readiness.json
# baseline (SKIPs with the same honest ladder when factory:local/socket absent).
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

# P3 of the modulation plan (scripts/harvest_behaviors.py): the review-side
# behavior harvest — joins verdicts, findings, outcome regressions and run
# stats from a `factory export laya` file into the per-model behavior dataset
# (eval/behaviors-<stamp>.jsonl, gitignored like the tranche exports) the
# modulation profiles are authored from. One-shot python3 in the runner image,
# repo mounted path-identically — NO network (a pure file join, unlike
# judge/eval which reach the LAN model server). Default input: the newest full
# eval/tranche-*.jsonl, else eval/laya-*.jsonl; the script errors cleanly when
# none exists. ARGS='<export.jsonl> [--out PATH]' to pin input/output.
harvest:
	$(DOCKER) run --rm \
		-v $(CURDIR):$(CURDIR) -w $(CURDIR) \
		--entrypoint python3 $(RUST_IMAGE) \
		scripts/harvest_behaviors.py $(ARGS)

# P3 of the modulation plan, build-side half (scripts/harvest_build_habits.py):
# detect build-habit failure modes in the factory's per-run JSONL agent traces
# (§3 P3) — the trace-side companion to the review-side `harvest` above. The
# traces live on the daemon's volume, NOT in the repo, so this target (unlike
# `harvest`) mounts FACTORY_TRACES_DIR read-only and passes it through so the
# script's default resolves inside the container. The factory-home volume is
# mounted read-only so agent_runs supplies DB-derived wall time and tokens (§8.5).
# Output: eval/build-habits-<stamp>.jsonl (gitignored) + per-role/per-model
# summaries on stdout. ARGS='<trace-dir> [--db PATH] [--out PATH]' to pin I/O.
FACTORY_TRACES_DIR ?= /mnt/coldStorage/factory-traces
harvest-build:
	$(DOCKER) run --rm \
		-v $(CURDIR):$(CURDIR) -w $(CURDIR) \
		-v $(FACTORY_TRACES_DIR):$(FACTORY_TRACES_DIR):ro \
		-v factory_factory-home:/var/lib/factory:ro \
		-e FACTORY_TRACES_DIR=$(FACTORY_TRACES_DIR) \
		--entrypoint python3 $(RUST_IMAGE) \
		scripts/harvest_build_habits.py $(ARGS)

# G9: the sampled production-traffic tranche — export the live laya corpus,
# sample a fraction of it (default 5%: the midpoint of the course's 1-10%
# band; widen with ARGS='--fraction 0.1' or env FACTORY_EVAL_SAMPLE_FRACTION),
# run the FIXED OpenJev judge over the sample, and append
# eval/prod-tranche-summary.tsv + a dated eval/prod-report-<stamp>.tsv.
# Two steps: the export reads the daemon's shared SQLite volume
# (`docker compose run factory`, the `cli` pattern — run from the repo
# root, the path-identical mount assumption `make cli` shares), then the
# tranche runs as one-shot python3 in the runner image, same shape as
# judge/eval (repo mounted path-identically, host network for the LAN
# model server, judge .env wildcard mount). The weekly `factory-eval`
# compose loop runs the same tranche after the drift scan (compose.yaml).
prod-tranche: image
	$(DOCKER) compose run --rm factory export laya --out $(CURDIR)/eval/tranche-manual.jsonl
	$(DOCKER) run --rm --network=host \
		-v $(CURDIR):$(CURDIR) -w $(CURDIR) \
		$(if $(wildcard /opt/discordmod/.env),-v /opt/discordmod/.env:/opt/discordmod/.env:ro,) \
		-e OPENJEV_BASE_URL=$${OPENJEV_BASE_URL:-} \
		-e OPENJEV_API_KEY=$${OPENJEV_API_KEY:-} \
		-e FACTORY_EVAL_SAMPLE_FRACTION=$${FACTORY_EVAL_SAMPLE_FRACTION:-0.05} \
		--entrypoint python3 $(RUST_IMAGE) \
		scripts/prod_tranche.py --export $(CURDIR)/eval/tranche-manual.jsonl $(ARGS)

# C-M11 reviewer replay scorer (gap G3): the pre-merge keep gate for
# prompts/*.md changes. For ONE reviewer role, runs the OLD prompt (--old-ref,
# default master) and the NEW prompt (working tree) over the same frozen
# cases (eval/replay-cases.jsonl: inline diff + plan, no checkout needed),
# and gates keeping the change: KEEP iff new overall >= floor AND capability
# passes did not drop (the anti-mask hard rule — an aggregate cannot mask a
# lost detection). --min-score FLOAT is an absolute bar; the default
# 'baseline' is the legacy eval-run semantics (score dropped = don't keep).
# Exit 0 KEEP / 1 REJECT / 2 infrastructure. The TSV report
# (eval/replay-report-*.tsv, gitignored) pins the instrument (model, old/new
# prompt blob SHAs, case-file hash, role, min_score, gate verdict).
# NOT wired into CI: the gate is a pre-merge operator act (spawns cost
# money); the weekly factory-eval scan stays the judge-drift canary.
# Reviewer roles only — planner/implementer/qa changes exit 2 mechanically.
# Model: the omlx reviewer-class endpoint (FACTORY_LLM_API_BASE /
# FACTORY_LLM_MODEL env; the defaults are the compose.yaml facts), NOT the
# OpenJev judge model. Bearer key rides FACTORY_LLM_API_KEY else the
# /opt/discordmod/.env fallback (mounted ro when present), same as `judge`.
# The two endpoint envs + the key pass through so a host override reaches
# the container; unset ones fall back to the script's defaults inside.
# ARGS='<score flags>'; e.g. `make replay ARGS='--role security'`.
replay:
	$(DOCKER) run --rm --network=host \
		-v $(CURDIR):$(CURDIR) -w $(CURDIR) \
		$(if $(wildcard /opt/discordmod/.env),-v /opt/discordmod/.env:/opt/discordmod/.env:ro,) \
		-e FACTORY_LLM_API_BASE=$${FACTORY_LLM_API_BASE:-} \
		-e FACTORY_LLM_MODEL=$${FACTORY_LLM_MODEL:-} \
		-e FACTORY_LLM_API_KEY=$${FACTORY_LLM_API_KEY:-} \
		-e OPENJEV_API_KEY=$${OPENJEV_API_KEY:-} \
		-e OPENJEV_BASE_URL=$${OPENJEV_BASE_URL:-} \
		--entrypoint python3 $(RUST_IMAGE) \
		scripts/replay_reviewers.py $(ARGS)

# C-M11 harvest: freeze past factory tasks into replay cases. Needs the
# registry checkouts (compose.yaml binds ${HOME}/DiscordMod, ${HOME}/factory,
# ${HOME}/discord-bot path-identically), so each is bind-mounted ro when
# present (wildcard-guarded like the .env mount). Reads a `factory export
# laya` file, freezes capability (blocking-finding) + known-good (clean
# merge) cases with inline diffs, dedupes by id, and never clobbers a
# curated:true row. ARGS='--export eval/laya-*.jsonl [--dry]'. The scorer
# itself never needs a checkout; only harvest does.
replay-harvest:
	$(DOCKER) run --rm --network=host \
		-v $(CURDIR):$(CURDIR) -w $(CURDIR) \
		$(if $(wildcard /opt/discordmod/.env),-v /opt/discordmod/.env:/opt/discordmod/.env:ro,) \
		$(if $(wildcard $(HOME)/DiscordMod),-v $(HOME)/DiscordMod:$(HOME)/DiscordMod:ro,) \
		$(if $(wildcard $(HOME)/factory),-v $(HOME)/factory:$(HOME)/factory:ro,) \
		$(if $(wildcard $(HOME)/discord-bot),-v $(HOME)/discord-bot:$(HOME)/discord-bot:ro,) \
		-e OPENJEV_API_KEY=$${OPENJEV_API_KEY:-} \
		-e OPENJEV_BASE_URL=$${OPENJEV_BASE_URL:-} \
		--entrypoint python3 $(RUST_IMAGE) \
		scripts/replay_reviewers.py harvest $(ARGS)

# P4 modulation A/B arm: profiled (P1 profile sections + the P2 reviewer
# gate contract) vs vanilla (the dark prompt state) for ONE reviewer role,
# over the SAME frozen cases (eval/replay-cases.jsonl) with the SAME
# scoring imported from replay_reviewers.py and the SAME KEEP gate:
# KEEP iff profiled overall >= floor AND capability passes did not drop
# (the anti-mask rule — a profile that trades a capability reversal for a
# known-good gain fails; §9.4 prices the reversal risk at 2.8%). The
# profile tree is read-only and pin-verified (an unpinned/mismatched
# profile is exit 2, never a fallback); config/repos.toml is NEVER read or
# written — the live [repos.modulation] table stays the owner's decision
# (plan §9.9.1). Exit 0 KEEP / 1 REJECT / 2 infrastructure; the TSV report
# (eval/ab-modulation-report-*.tsv, gitignored) pins the instrument
# (script shas, gate-rules sha, profile pins, case sha, role, min_score,
# gate verdict, per-case reversals). NOT wired into CI: pre-merge operator
# act, same standing as `make replay`. Reviewer roles only.
# ARGS='<flags>'; e.g. `make ab-modulation ARGS='--role security'`.
ab-modulation:
	$(DOCKER) run --rm --network=host \
		-v $(CURDIR):$(CURDIR) -w $(CURDIR) \
		$(if $(wildcard /opt/discordmod/.env),-v /opt/discordmod/.env:/opt/discordmod/.env:ro,) \
		-e FACTORY_LLM_API_BASE=$${FACTORY_LLM_API_BASE:-} \
		-e FACTORY_LLM_MODEL=$${FACTORY_LLM_MODEL:-} \
		-e FACTORY_LLM_API_KEY=$${FACTORY_LLM_API_KEY:-} \
		-e OPENJEV_API_KEY=$${OPENJEV_API_KEY:-} \
		-e OPENJEV_BASE_URL=$${OPENJEV_BASE_URL:-} \
		--entrypoint python3 $(RUST_IMAGE) \
		scripts/ab_modulation.py $(ARGS)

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
.PHONY: ab-modulation
