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
make daemon    # docker compose up: the factory daemon (worker loop, lease TTL 60 s)
make daemon-logs
make cli ARGS='status'    # one-shot CLI against the daemon's shared SQLite volume;
# ARGS also takes `run "..." --repo discordmod` (plan Q&A + approval are interactive;
# after approval the run exits and the daemon implements), `approve <task>`,
# `escalate <task> [--abandon]`, `ack <task>` (ack pending security
# escalations per 8A §5; resumes a task parked Escalated by them), `stop [--force]`. GITHUB_TOKEN (or
# /run/secrets/github_token) is needed for PR creation. Mounts: docker.sock,
# DiscordMod checkout, worktrees root, factory-home volume (the event DB),
# deploy key + known_hosts, omp config.
```

Status: **M3 done** — the daemon verifies every PR head per
`docs/specs/8A-verification-contracts.md`: CI watch + fix loop (≤5 reruns, each
reproducible via the registry `ci_repro` command), correctness + security reviewers
against one frozen head SHA in read-only worktrees (verdict dedupe, class/severity
classification, ≤3 rounds), a security-escalation gate cleared by `factory ack`, the
single `merge_ready` predicate re-evaluated on every relevant event, merge-ready PR
presentation, and a merge observer that closes rows whose PR a human already merged.
Proven live on DiscordMod: a seeded red floorplan gate became `merge_ready` PR
[#19](https://github.com/Ajohnson-1/DiscordMod/pull/19); a seeded hardcoded-token
Tier 2 change flows through the review round
[#20](https://github.com/Ajohnson-1/DiscordMod/pull/20); a PR-Agent advisory pass
runs on every factory PR. M2's durable SQLite event log + worker
([#17](https://github.com/Ajohnson-1/DiscordMod/pull/17)) and M1's thin slice
([#16](https://github.com/Ajohnson-1/DiscordMod/pull/16)) shipped earlier.
Next (M4): full docker sandbox policy (network/mounts/token files), protected-path
enforcement + CI re-check, `factory takeover`/resume, trace secret redaction, and
recovery fault-injection tests.
