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
make eval      # M5 S4 standing capacity (cybernetic plan A5): the scheduled eval
               # scan — eval/cases.jsonl through the laya judge (detects JUDGE
               # drift), environment drift (runner image, policy script, repos.toml),
               # and GitHub API-shape canaries (eval/fixtures/). The compose
               # `factory-eval` service reruns it weekly; dormant-control drills
               # (C3) follow the schedule in docs/drills.md; the quarterly
               # regulator review (§4 M6 + §8) is docs/ops-quarterly.md.
```

Status: **M4 done** — the sandbox is a policy, not a suggestion: deny-by-default
egress via the `FACTORY-Egress` nftables chain on `factory-task-net` (github +
registry + the runtime LLM endpoint by resolved IPv4, everything else dropped,
fail-closed before launch), per-launch 0400 task-token files mounted at
`/run/secrets/task_token` (revoked on every return/park/boot bounce),
protected-path rejection before push (`ProtectedPathsUndeclared`, drift∩protected
⇒ Tier 3 delta), CI re-checks judging PRs against the base commit's policy
(`recheck.yml` here, `factory-policy` on DiscordMod), `factory takeover`/`resume`
for human worktree edits, trace secrets redacted before store insert, and
`factory status` printing each task's effective `TaskSpec`. Proof runs in
`docs/m4-exit-runs.md`. The CI re-check backstops are themselves merged and
green on real PRs: DiscordMod [#22](https://github.com/Ajohnson-1/DiscordMod/pull/22)
(judge files) and [#24](https://github.com/Ajohnson-1/DiscordMod/pull/24)
(`factory-policy` job, green on its own protected `ci.yml` diff because the
body declared it), factory [#1](https://github.com/Ajohnson-1/factory/pull/1)
(`policy-recheck` success on a protected `Makefile` diff); task 7 shipped via
its merge-ready PR [#21](https://github.com/Ajohnson-1/DiscordMod/pull/21)
through the daemon's CI fix loop. M3's verification loops
([#19](https://github.com/Ajohnson-1/DiscordMod/pull/19),
[#20](https://github.com/Ajohnson-1/DiscordMod/pull/20)), M2's durable event log
([#17](https://github.com/Ajohnson-1/DiscordMod/pull/17)) and M1's thin slice
([#16](https://github.com/Ajohnson-1/DiscordMod/pull/16)) shipped earlier.
Next (M5): maintainability reviewer, repo #2, factory self-modification
(`self_modification` is now raised), deploy ownership, Laya dataset export.
