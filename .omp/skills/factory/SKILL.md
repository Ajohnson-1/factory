---
name: factory
description: Use when operating the factory repo — building/testing via make gates, driving the daemon and cli, eval/judge, egress smoke, runner image, and the docs→Trilium upkeep loop. Everything runs in containers; nothing installs on the host.
---
<!-- Twin: `skills/factory/SKILL.md` is the staged copy mounted read-only at `/skills` into opted-in task containers (P3.10). Keep the two copies in sync when editing. -->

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
| `make daemon` | `docker compose up -d factory` (creates `~/factory-worktrees`, `/mnt/coldStorage/factory-traces`) |
| `make daemon-logs` | `docker compose logs -f factory` |
| `make cli ARGS='...'` | one-shot CLI against the daemon's shared SQLite volume (below) |
| `make eval` | standing eval scan: fixtures (offline canaries), env (toolchain drift), cases (live OpenJev judge) |
| `make judge ARGS='<file>.jsonl [--post-hoc --weights q,p,r]'` | score an exported laya dataset through the live OpenJev decision model (omlx `/v1/systemone`, 192.168.0.7:8088); bare `make judge` judges the newest `eval/laya-*.jsonl` |
| `make prod-tranche [ARGS='--fraction 0.1']` | G9 sampled production tranche: export the live laya corpus, sample a fraction (default 5%, the midpoint of the course's 1-10% band), judge the sample through the fixed instrument; appends `eval/prod-tranche-summary.tsv` + dated report (weekly via the `factory-eval` loop) |
| `make egress-smoke PROBE=<script.py>` | launch a container on `factory-task-net` behind the FACTORY-Egress chain and print what a task agent can see |
| `make sync-trilium` | mirror repo docs + host omp memories → Trilium (edit-safe, see below) |

### cli examples

`GITHUB_TOKEN` must be exported on the host for PR creation. Mounts are
path-identical to the daemon service because task containers are siblings.

```sh
make cli ARGS='run "fix X" --repo discordmod'   # launch a task
make cli ARGS='status'                          # event-log status
make cli ARGS='approve N'                       # approve a parked protected-path delta
make cli ARGS='stop [--force]'                  # stop the daemon
```

`[settings] yolo_mode = true` in `config/repos.toml` (owner directive 2026-12-16):
plans auto-approve — the daemon records plan approval itself (actor `yolo`) for rows
parked `AwaitingPlanApproval`, and the CLI skips its approval prompt. Security acks
and human merge are unchanged; set `false` to restore the per-plan human gate (the
daemon re-reads the registry every tick, no restart). `factory status` prints the
raised flag.

## Protected paths (13A §2)

`config/repos.toml`, `scripts/**`, `.github/workflows/**`, `compose.yaml`,
`RewritePlan.md`, `docs/specs/**`, and the core/gate crates are protected:
a task PR touching them must declare the delta and pass `factory approve`
before push — enforced mechanically by the daemon and CI, not by review.

## Docs, memory & Trilium upkeep

Canonical repo docs: `docs/` (specs 8A/11A/12A/13A, onboarding, ops),
`review-guide/` (reviewer ground truth), `plans/`, `research/`,
`RewritePlan.md` — canonical in git. Trilium (http://192.168.0.172:8080)
is the memory/notes backend with four root books:

- `factory-docs/` — mirror of the repo docs above (read surface).
- `omp-memory/` — mirror of the host omp `local`-backend artifacts
  (`~/.omp/agent/memories/`); local files stay the pipeline output,
  `make sync-trilium` refreshes the mirror (host sessions run it after
  consolidation; never edit the mirror directly).
- `notes/` — canonical session notes/handoffs/plans, one book per repo
  (`notes/factory/`, `notes/DiscordMod/`, …) plus `notes/shared/`.
  Written directly via Trilium MCP tools; no filesystem tree (`~/notes/`
  retired 2026-12-11, backup tarball on `/mnt/coldStorage`).
- `vault-import/` — one-time import of the retired Obsidian vault's
  vault-only notes (`knowledge/`, `repos/`); vault-stack is no longer
  synced to.

When a change alters behavior or documented facts:

1. Update the repo doc in the same change (repo is canonical for docs).
2. Run `make sync-trilium`.

`sync-trilium` copies managed trees repo → Trilium `factory-docs/` plus
host omp memories → `omp-memory/`, edit-safe: a note edited in Trilium
since the last sync is **skipped and reported**, never clobbered (state:
`.trilium-sync-state.json`, gitignored). Annotations belong in new
Trilium notes, not edits to mirrored ones. Task containers reach
Trilium via a staged Trilium-only `/agent/mcp.json` + per-repo
`egress_allow` (`192.168.0.172:8080`); see 11A §2.

Interactive architecture map: `http://192.168.0.157:4378/` — regenerate
with the floorplan skill after significant code changes.