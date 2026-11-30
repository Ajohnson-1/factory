# factory

A personal agentic software factory: a prompt goes in, a reviewed, CI-green
pull request comes out — with a human at every decision that matters.

This repo is the Rust rewrite (`RewritePlan.md`) of the v0 factory
(`Poop Factory v0 Spec.md`, reviewed in `FreshStartSpec.md`). The Trello-driven
Node implementation is retired; its history is kept in git. GitHub + terminal
are the only surfaces.

## How it works (one sentence)

The **orchestrator owns the workflow; agents perform work within it**: a pure
event-sourced state machine (`factory-core`) drives omp agents that execute in
disposable docker task containers, bounded by plan-version approval, budgets,
and deterministic verification — humans approve plans and merge PRs.

## Layout

| Path | What |
| --- | --- |
| `RewritePlan.md` | The binding engineering plan: decisions, P0/P1 mechanisms, milestones M0–M5 |
| `docs/specs/8A-verification-contracts.md` | Review rounds, findings, merge-readiness |
| `docs/specs/11A-execution-security.md` | Sandbox, credentials, enforcement |
| `docs/specs/12A-orchestration-recovery.md` | Events, leases, crash recovery |
| `docs/onboarding/discordmod.md` | First-repo preflight |
| `crates/factory-core` | Events, state machine, plans, tiers, budgets, findings (pure, IO-free) |
| `crates/factory-store` | SQLite event log + projections (M2) |
| `crates/factory-orchestrator` | Worker, leases, recovery (M2) |
| `crates/factory-agent` | Replaceable `AgentRuntime` boundary (omp adapter M1) |
| `crates/factory-exec` | Docker sandbox launch + enforcement (M1/M4) |
| `crates/factory-git` | Worktree-per-task operations |
| `crates/factory-github` | PRs, checks, reviews, scoped tokens |
| `crates/factory-verify` | Deterministic checks, review aggregation, `merge_ready` |
| `crates/factory-cli` | The `factory` binary: run/approve/answer/status/stop/takeover/daemon |
| `review-guide/` | Per-area review ground truth (carried; feeds reviewers + the Laya dataset) |
| `eval/cases.jsonl` | Golden tasks (carried) |
| `prompts/` | Stage prompt seeds (being rewritten for the terminal/GitHub contract) |

## Dev loop

Nothing is installed on the host — every cargo invocation runs in a container
(`factory-runner-rust:local` — cargo + git in one image, the crate tests need
git — with cached target/registry volumes):

```bash
make runner    # factory-runner-rust:local (agent sandbox image; also the gate image)
make test      # cargo test --workspace, in-container
make clippy    # cargo clippy -- -Dwarnings
make fmt       # cargo fmt
make image     # factory:local (daemon + cli; ships docker CLI, git+ssh, prompts, config)
make run ARGS='run "fix the typo in X" --repo discordmod'   # one M1 run;
# GITHUB_TOKEN must be exported on the host (PR creation). Mounts: docker.sock,
# DiscordMod checkout, worktrees root, deploy key + known_hosts, omp config.
```

Status: **M1 done** — the first end-to-end `factory run` against DiscordMod
shipped: prompt → omp planner (terminal Q&A) → plan approval (hash-bound) →
worktree + omp implementer in its task container → fmt/clippy/test checks →
deploy-key push → [DiscordMod#16](https://github.com/Ajohnson-1/DiscordMod/pull/16),
awaiting human merge. State is in-memory (the CLI drives the flow inline);
the durable event store and daemon worker loop arrive in M2.
Next (M2): SQLite event log + orchestrator worker per `docs/specs/12A-*.md`.
