---
name: factory
description: Use when operating the factory repo — building/testing via make gates, driving the daemon and cli, eval/judge, egress smoke, runner image, and the docs→Obsidian-vault upkeep loop. Everything runs in containers; nothing installs on the host.
---

# Factory repo operations

The factory is an event-sourced orchestrator that runs omp agents in
disposable docker containers to turn prompts into reviewed, CI-green PRs.
Read `RewritePlan.md` before changing anything architectural.

## Iron rules (AGENTS.md)

1. **Host = docker only.** Never install on the host; never invoke
   cargo/omp/builds directly — every gate below shells into a container.
2. State transitions are exactly `factory_core::state::apply`; new
   states/events go through the event enum, never side channels.
3. No Trello, no Node.js — JS-era artifacts are legacy, history is in git.
4. Security is mechanical: `factory-exec::spec_violations` and protected-path
   checks reject launches/PRs regardless of agent or reviewer verdicts.
5. Tests are the contract: behavior changes need a failing-then-green test,
   run in-container via `make test`.

## Commands

All gates run in `factory-runner-rust:local` with named volumes
(`factory-cargo-target`, `factory-cargo-registry`) for cache durability.

| Target | What it does |
|---|---|
| `make build` | `cargo build --workspace` (in-container) |
| `make test` | `cargo test --workspace` — the contract gate |
| `make clippy` | clippy `--all-targets -Dwarnings` |
| `make fmt` | `cargo fmt --all` |
| `make runner` | rebuild the agent runner image (stages host `~/.local/bin/omp` into it) |
| `make image` | build the factory daemon/cli runtime image (depends on `release-bin`) |
| `make release-bin` | release build + copy the binary out of the target volume to `.docker-bin/factory` |
| `make daemon` | `docker compose up -d factory` (creates `~/factory-worktrees`, `~/factory-traces`) |
| `make daemon-logs` | `docker compose logs -f factory` |
| `make cli ARGS='...'` | one-shot CLI against the daemon's shared SQLite volume (below) |
| `make eval` | standing eval scan: fixtures (offline canaries), env (toolchain drift), cases (live OpenJev judge) |
| `make judge ARGS='<file>.jsonl [--post-hoc --weights q,p,r]'` | score an exported laya dataset through the live OpenJev decision model (omlx `/v1/systemone`, 192.168.0.126:8088); bare `make judge` judges the newest `eval/laya-*.jsonl` |
| `make egress-smoke PROBE=<script.py>` | launch a container on `factory-task-net` behind the FACTORY-Egress chain and print what a task agent can see |
| `make sync-vault` | mirror repo docs → Obsidian vault (edit-safe, see below) |
| `make push-vault` | vault folder → headless livesync db → CouchDB (mirror + sync) |

### cli examples

`GITHUB_TOKEN` must be exported on the host for PR creation. Mounts are
path-identical to the daemon service because task containers are siblings.

```sh
make cli ARGS='run "fix X" --repo discordmod'   # launch a task
make cli ARGS='status'                          # event-log status
make cli ARGS='approve N'                       # approve a parked protected-path delta
make cli ARGS='stop [--force]'                  # stop the daemon
```

## Protected paths (13A §2)

`config/repos.toml`, `scripts/**`, `.github/workflows/**`, `compose.yaml`,
`RewritePlan.md`, `docs/specs/**`, and the core/gate crates are protected:
a task PR touching them must declare the delta and pass `factory approve`
before push — enforced mechanically by the daemon and CI, not by review.

## Docs & vault upkeep

Canonical docs: `docs/` (specs 8A/11A/12A/13A, onboarding, ops),
`review-guide/` (reviewer ground truth), `plans/`, `research/`,
`RewritePlan.md`. The Obsidian vault (`~/vault-stack/vault`, E2EE over
self-hosted LiveSync/CouchDB) mirrors them for reading on devices.

When a change alters behavior or documented facts:

1. Update the repo doc in the same change (repo is canonical).
2. Run `make sync-vault push-vault`.

`sync-vault` copies managed `.md` trees repo → vault and is edit-safe: a
note edited on a device since the last sync is **skipped and reported**,
never clobbered (state: `.vault-sync-state.json`, gitignored). Vault-only
notes (`knowledge/`, `repos/`, overviews) are never touched. Annotations
belong in new vault notes, not edits to mirrored ones.

Interactive architecture map: `http://192.168.0.157:4378/` — regenerate
with the floorplan skill after significant code changes.