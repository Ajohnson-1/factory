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
| `docs/specs/14A-discord-bridge.md` | Park notifications to Discord + allowlisted replies/buttons |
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
| `crates/factory-discord` | Discord bridge sidecar: outbox drain, gateway, REST (14A) |
| `crates/factory-web` | Web interface: dashboards, task actions, settings (compose-network-internal 4380, Caddy-fronted; docs/web-ui.md) |
| `review-guide/` | Per-area review ground truth (carried; feeds reviewers + the Laya dataset) |
| `eval/cases.jsonl` | Golden tasks (carried) |
| `eval/readiness.json` | The pinned agent-readiness baseline (gap P2.8): the 4-axis score per registered repo; `factory readiness` writes it, `readiness --check` (run by `make eval`) gates against it |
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
# escalations per 8A §5; resumes a task parked Escalated by them), `stop [--force]`, `readiness [--check]` (gap P2.8 agent-readiness score: pin eval/readiness.json, or gate against it), `cleanup [--build-cache]` (the host-hygiene sweep of 12A §11 — the daemon runs it hourly on its own; the verb is the on-demand handle). GITHUB_TOKEN (or
# /run/secrets/github_token) is needed for PR creation. Mounts: docker.sock,
# DiscordMod checkout, worktrees root, factory-home volume (the event DB),
# deploy key + known_hosts, omp config.
# Web interface: `factory web` — compose service `factory-web`, internal 4380
# behind Caddy only (no published port by construction): dashboards, task
# actions, settings editing; docs/web-ui.md.
make eval      # M5 S4 standing capacity (cybernetic plan A5): the scheduled eval
               # scan — eval/cases.jsonl through the OpenJev decision-model judge (detects JUDGE
               # drift), environment drift (runner image, policy script, repos.toml, agent-readiness baseline),
               # and GitHub API-shape canaries (eval/fixtures/). The compose
               # `factory-eval` service reruns it weekly; dormant-control drills
               # (C3) follow the schedule in docs/drills.md; the quarterly
               # regulator review (§4 M6 + §8) is docs/ops-quarterly.md.
make prod-tranche  # G9: sampled production-traffic judging — export the live
               # laya corpus, sample a fraction (default 5%, the midpoint of the
               # course's 1-10% band; env FACTORY_EVAL_SAMPLE_FRACTION), run the
               # fixed OpenJev judge over the sample, append
               # eval/prod-tranche-summary.tsv + dated eval/prod-report-<stamp>.tsv.
               # The compose `factory-eval` loop runs it weekly after the drift scan.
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

## Deploy

`factory deploy <repo> <stage> [--config <registry.toml>]` — the factory
drives its own deploys. This is a daemon/operator-side op, never a task: the
task sandbox sees no docker socket and no deploy key (11A §2), so the
docker-ssh driver talks ssh to the deploy host from this process and the self
driver runs in place through LocalRunner. Exit codes pass through verbatim:
0 ok / 1 remote or local command failed / 2 config-preflight (fail-closed,
ZERO remote calls); `verify` maps its own verdict the same way (0 PASS /
1 FAIL / 2 config). A stage belongs to its driver — running one the driver
cannot serve is a loud exit-2 refusal. All stages take `--dry-run`: prints
the resolved spec + the planned stage, zero remote calls.

| Stage | Driver | What |
| --- | --- | --- |
| `build [--ref <ref>]` | docker-ssh | resolve a ref on the deploy host (default: `base_branch`) to a full sha, build `<image_repo>:sha-<short7>` there — host-local image, never pushed; the stdout tail `SHA=/SHORT=/IMAGE=` is the scheduler contract |
| `deploy --sha <full-sha>` | docker-ssh | compose up + one append-only `.deploy-history` entry; the sha is `build`'s `SHA=` line — missing `--sha` is exit 2 |
| `rollback` | docker-ssh | bounce to the second-to-last `.deploy-history` entry (no rebuild; appends an `action:"rollback"` entry) |
| `verify` | both | the post-deploy gate: JSON verdict on stdout, human summary on stderr, `[VERIFY:PASS]/[VERIFY:FAIL]` grammar |
| `self` | self | fast-forward the runtime clone to `origin/<base_branch>` and arm the detached daemon restart (`systemd-run --user`; `FACTORY_DEPLOY_FORCE` bypasses the idempotence guard). Run it on the HOST as the `factory` user — the daemon container does not mount the systemd user bus, so inside it the arm fails loudly (exit 1) |

```bash
# make cli forwards only GITHUB_TOKEN, and the docker-ssh driver needs
# DEPLOY_HOST in the CLI env even for --dry-run (the host preflight runs
# before the dry-run prints) — pass it on the compose run:
docker compose run --rm -e GITHUB_TOKEN -e DEPLOY_HOST factory \
  deploy discordmod build --dry-run &&
  docker compose run --rm -e GITHUB_TOKEN -e DEPLOY_HOST factory deploy discordmod build
# then: deploy discordmod deploy --sha <SHA= from build>, then verify
factory deploy factory self   # self driver, on the host as the factory user
```

The target is the registry's `[repos.deploy]` sub-table — `driver`
(`docker-ssh | self`; an unknown spelling exits 2, never a silent pick),
`dir` (compose dir / runtime clone), `repo_url`, `image_repo` (docker-ssh
only), `base_branch`; absence of the sub-table means the deploy
target is unowned and the command refuses — absence is never a guess.
Resolution chain: hard-coded defaults < `DEPLOY_*` env overrides
(`DEPLOY_DRIVER/HOST/USER/KEY/DIR/REPO/IMAGE_REPO/BASE_BRANCH/ACTOR`) <
registry — except `host` and `deploy_actor`, which come from the environment
only (a machine address is not registry policy). **The docker-ssh driver
requires `DEPLOY_HOST` and has no default**: unset or explicitly empty exits
2 with zero remote calls; `self` legitimately runs with no host. Host
provisioning and day-2 ops: `docs/deploy-host.md`; the append-only
`.deploy-history` format and env/secret-values-never-logged invariants:
`review-guide/deploy-ssh.md`.
