# Poop Factory — Rust Rewrite Plan

Derived from `Poop Factory v0 Spec.md` + the review in `FreshStartSpec.md`.
This document is the executable engineering spec for the rewrite. It replaces
the Node/Trello factory entirely (the old daemon is not running; the checkout
is available for full cutover).

## 1. Decision record (all closed)

| # | Question | Decision |
| --- | --- | --- |
| 1 | Product scope | **Own the entire delivery process.** Agents are replaceable infrastructure; orchestration, policy enforcement, verification, and the audit trail are the asset. |
| 2 | Trello | **Full retire.** GitHub + terminal are the only surfaces. The board contract (docs/factory.md) is dead; nothing carries its tag/watermark semantics forward. |
| 3 | Sandbox | **Docker sidecars per task** (docker 29.9.2 on this box, user in docker group). systemd-run kept as a dev-mode fallback behind the same trait. |
| 4 | First repo | **DiscordMod** (`Ajohnson-1/DiscordMod`, Rust workspace, GH Actions `ci.yml`, deploy key `factory_github_deploy_discordmod_ed25519` already provisioned). |
| 5 | Agent runtime | `omp` behind the `AgentRuntime` trait, executed **inside the runner container** (binary baked into the image, host copy never invoked directly). Replaceable: new runtime = new runner image layer. |
| 6 | State storage | SQLite (rusqlite, bundled, WAL), canonical. Plans stored as versioned rows + artifacts; PR links the artifact. |
| 7 | CI | GitHub Actions via octocrab (DiscordMod already has it). |
| 8 | Reviewers | Correctness + security first. Maintainability at M5. |
| 9 | Notifications | Terminal only. |
| 10 | Budgets | Conservative per-tier defaults, tunable in config; reserved cleanup budget on exhaustion. |
| 11 | Laya | Existing container at `127.0.0.1:8788` (`laya-typed-decisions`). v1 = record the dataset from day one; scoring via deterministic metrics + LLM judge. Laya adapter is a thin HTTP client, not an architectural dependency. **Retired 2026-12-08: replaced by OpenJev-Flash-9B-MLX served on omlx (192.168.0.126:8088) via `/v1/systemone`; the factory judge moved to `scripts/judge_openjev.py`.** |
| 12 | Factory deployment | Factory daemon runs as a docker service on this host (same pattern as the discordmod compose stack), so the sandbox mechanism and the daemon runtime are the same thing. |
| 13 | Toolchain | **Nothing is installed on the host.** cargo/rustc run in `rust:1-slim` containers (mounted workspace + cached target volume); the daemon and CLI ship as images; agent execution uses a per-language runner image with toolchain + `omp` + git baked in (DiscordMod: `factory-runner-rust`). The host needs only what it already has: docker, git, the omp binary (baked into the runner image at build time). |

## 2. What the review fixed in the design (P0/P1 → mechanism)

| Review finding | Mechanism in the Rust design |
| --- | --- |
| Worktree ≠ sandbox | `factory-exec` launches every agent as a docker container: worktree bind-mounted rw, repo checkout ro-or-absent, host `$HOME` and `~/.ssh` not mounted, env scrubbed to an explicit allowlist, `--network` set per role (implementer: GitHub-only allowlist where the host supports it; reviewers: none beyond GitHub), short-lived least-privilege token injected as a file mount, not an env var. |
| Security reviewer is advisory | Enforcement is deterministic code in `factory-verify` (pre-PR) and a CI job (re-check). A reviewer's "approve" never relaxes a policy; only the orchestrator's predicate does. |
| Orchestration underspecified | Append-only `task_events` log; state is a transactional projection of events; explicit `apply(state, event) -> Result<Transition>` pure function; task lease (`lease_owner` + `lease_expires`, heartbeat, expiry = resumable, NOT failure); dedupe unique index `(source, external_id)` on events; interrupted-run vs failed-task are distinct event codes. |
| Approval binds nothing | `plan_versions(id, task_id, hash, body, tier, scope_paths, protected_path_decls, acceptance_criteria)`; `approvals(plan_version_id, actor, ts)`. Implementer receives one immutable version. Touched-paths diff vs declared blast radius is computed deterministically; material deviation → `SCOPE_DRIFT_DETECTED` event → back to awaiting-approval for the delta. |
| Protected paths by prompt | Policy lives **outside the worktree** (factory DB + exported per-repo config), keyed by repo id. `factory-verify` rejects unauthorized paths before PR; CI workflow re-checks. The policy source cannot be edited by a task because it is not in the checkout the task sees. |
| Round ambiguity | Round = frozen head SHA. `factory-verify` fetches `git diff base...sha`, runs deterministic checks, dispatches all reviewers against that exact SHA, consolidates findings (dedupe by file+line+defect key; classify blocking / suggestion / question / false-positive), one implementer fix batch → new SHA → next round. Max 3. |
| Merge-readiness semantics | `merge_ready` predicate evaluated against the **current PR head SHA**: plan approval valid for the head (no drift) AND required checks green for that SHA AND all required reviewers approved that SHA AND no open blocking findings AND no pending security escalations. Re-evaluated on every `Synchronize`/check event. |
| Cost model | Per-tier budgets: tokens, wall-clock, agent invocations, tool calls, CI reruns (≤5), PR updates, review rounds (≤3), concurrent tasks, dollars. Exhaustion emits `BUDGET_EXHAUSTED`, then spends from the reserved cleanup budget to post the escalation summary and park the task. |

## 3. Workspace layout

```
factory/                    # this repo, rewritten
├── Cargo.toml              # workspace
├── Makefile                # host dev loop: every target shells into docker (build/test/clippy in rust:1-slim, target cache volume)
├── Dockerfile              # factory daemon+cli image (multi-stage: build in rust:1-slim, runtime = minimal + git)
├── compose.yaml            # factory daemon service, bind mounts (repos, factory-home volume); joins the existing docker host
├── images/runner-rust/     # agent runner image: cargo toolchain + omp + git baked; registry entry names the runner per repo
├── crates/
│   ├── factory-core/       # types, event enum, pure transitions, plan/tier/budget/finding models
│   ├── factory-store/      # SQLite: events, projections, leases, costs, traces, redaction
│   ├── factory-orchestrator/# worker loop, scheduling, recovery, cancellation, escalation
│   ├── factory-agent/      # AgentRuntime trait + omp adapter (exec in runner container, JSONL trace, usage)
│   ├── factory-exec/       # sandbox backends: docker (default), systemd-run (dev)
│   ├── factory-git/        # worktree/branch ops via git CLI (runs inside the daemon container; repos bind-mounted)
│   ├── factory-github/     # octocrab: PRs, checks, reviews, short-lived token mint
│   ├── factory-verify/     # deterministic checks, rounds, dedupe, merge_ready, policy enforcement
│   └── factory-cli/        # `factory` binary: run/approve/answer/status/stop/takeover
├── config/                 # repos.toml registry (path, base branch, CI, runner image, protected paths, reviewer domains)
├── prompts/                # planner.md, implementer.md, correctness.md, security.md (from old docs/factory-prompts, rewritten)
├── review-guide/           # carried: per-area ground-truth docs (labeled reviewer data)
├── eval/                   # carried: cases.jsonl → golden tasks
└── docs/                   # this plan, lifecycle spec, §11A sandbox model, §12A recovery, §8A verification contracts
```

CLI ↔ daemon on one host: the `factory` binary ships in the same image as the daemon. Interactive commands (`run`, `answer` with terminal Q&A) run as `docker run -it` against the shared SQLite volume (WAL handles same-host multi-process access; all writes are append-only events); read/decide commands (`approve`, `status`, `takeover`) may also run via `docker exec` into the daemon container. The host just runs `docker`. The daemon container gets `/var/run/docker.sock` (task containers are launched as siblings on the host daemon, not nested) plus read-only mounts of the repo checkouts and the GitHub deploy key; task containers see only their worktree, a token file, and scrubbed env.

State machine (derived from events; the review's event names verbatim plus the deltas):

```
TASK_CREATED → PLANNING_STARTED → (ASKS...) → PLAN_GENERATED(vN)
→ PLAN_APPROVED(vN, hash) → WORKTREE_CREATED → IMPLEMENTATION_STARTED
→ SCOPE_DRIFT_DETECTED? → PLAN_APPROVED(vN+1)?
→ PR_CREATED → CI_STARTED / REVIEW_STARTED(sha)
→ FINDINGS_CONSOLIDATED → (IMPLEMENTATION_RESUMED → PR_UPDATED)* ≤3
→ MERGE_READY(sha) → MERGED | ESCALATED | CANCELLED | REJECTED
+ RUN_INTERRUPTED ≠ TASK_FAILED; LEASE_EXPIRED → RESUME; HUMAN_TAKEOVER as first-class
```

## 4. Carried forward from the old repo

- `docs/review-guide/*.md` → `review-guide/` (per-area review ground truth; feeds reviewer prompts; part of the day-one Laya dataset).
- `eval/cases.jsonl` → `eval/` (golden tasks).
- `docs/factory-prompts/*` → `prompts/` (stage prompts rewritten for terminal/GitHub contract, board references stripped).
- `.env.example` inventory → per-repo secret registry (what exists, so redaction can be verified).
- Everything else — Trello daemon, board contract, JS deploy runners, jest suite, package.json — deleted at cutover. git history keeps them.

## 5. Day-one security floor (moved earlier than the review's M4)

Agents execute arbitrary repo code from M1, so even in Milestone 1:
- env scrubbed to an explicit allowlist; no `~/.ssh`, no host `.env` inside the sandbox;
- repo-scoped, task-scoped GitHub token that cannot push `master`/`main`, merge, or change settings;
- one worktree container per task, removed on terminal state (cancel keeps the worktree, deletes the container).
Full network allowlisting + mount policy harden at M4; self-modification stays gated behind M4 completion.

## 6. Milestones and exit criteria

| M | Build | Exit criterion |
| --- | --- | --- |
| 0 | Docker-only build harness (`Makefile` targets → `rust:1-slim` with mounted workspace + named target-cache volume); workspace scaffold with all 9 crates compiling **in-container**; docs/spec 8A/11A/12A written; DiscordMod onboarding preflight recorded (branch cleanliness, build/test commands `cargo test`/`make`, CI config, branch protection, protected paths, secret scan, GitHub permissions) | `make test` green in-container; preflight doc in `docs/onboarding/discordmod.md`; zero host installs performed |
| 1 | End-to-end thin slice, **in-memory state**: `factory run "prompt" --repo discordmod` → omp planner (terminal Q&A) → plan approval → omp implementer in docker+worktree → `cargo test` locally → PR on GitHub | One real DiscordMod PR born from one prompt, human merges |
| 2 | SQLite event log + orchestrator worker: restart resume, lease expiry, idempotent replay, `factory stop` (graceful + forced), per-tier budgets | `docker rm -f` the daemon mid-implementation → restart → task resumes at the right step, no duplicate PR |
| 3 | CI watch + fix loop; correctness + security reviewers; SHA-frozen rounds; finding dedupe/classification; escalation summary; `merge_ready` predicate | A seeded CI failure and a seeded security finding each flow through bounded loops to either MERGE_READY or a useful escalation |
| 4 | Full docker sandbox policy (network, mounts, token files); protected-path enforcement + CI re-check; `factory takeover` / resume; trace secret redaction; recovery fault-injection tests | Proof test: agent in sandbox cannot read host keys/.env; PR touching a protected path without authorization is rejected before creation |
| 5 | Maintainability reviewer; repo #2 registered; factory self-modification; deploy ownership (the docker-ssh / self driver logic reimplemented); Laya dataset export + LLM-judge scoring against `127.0.0.1:8788` events | A factory PR to the factory repo merges through the factory itself |
| 6 | Obsidian vault with self-hosted [obsidian-livesync](https://community.obsidian.md/plugins/obsidian-livesync): a CouchDB container on this docker host, port `5984` bound to the LAN, vault content covering the factory itself, every repo the factory runs (docs/review-guide as editable notes), and the general team knowledge base. Clients connect over the local network; credentials per user, no anonymous writes. | A note created on one device appears on another within the sync window, with no conflict records in the `_localdocs` db |

Success metrics per v0 spec §14, measured from events (human minutes per merged PR is derived from ask/approval event timestamps).

Status 2026-11-30: **M1 exit met** — one prompt produced
[Ajohnson-1/DiscordMod#16](https://github.com/Ajohnson-1/DiscordMod/pull/16)
(plan approval → implementer container → in-container fmt/clippy/test →
deploy-key push → PR), human merge pending. The daemon-side plumbing the
thin slice proved out: sibling launches capture stdout/stderr via
`factory-exec::capture_stdio`; git transports carry explicit URLs and the
deploy key (`fetch_ssh`/`push_branch`); implementer containers mount the
primary checkout at its host path (`Mount::repo_store`) so the linked
worktree's gitdir resolves.

Status 2026-11-30: **M2 exit met** — state is now the durable SQLite event log
and the daemon container owns the workflow. The exit scenario ran live: a prompt
approved in the terminal (`factory run` hands off at `Approved`) was implemented
by the daemon; `docker rm -f` of the daemon mid-implementation → restart → the
next claim took over the expired lease (`LeaseExpired` + the orphan run recorded
`AgentRunInterrupted` — state-identity appends), re-dispatched the same step on
the existing worktree, and the task ended at exactly one PR
([Ajohnson-1/DiscordMod#17](https://github.com/Ajohnson-1/DiscordMod/pull/17)).
`factory stop --force` signals in-flight runs DURING the drive (watcher thread,
one heartbeat period) and parks with zero failure events; graceful stop drains
the current step up to `FACTORY_DRAIN_SECS` and parks the same way. A tier-1
task really exhausted its token budget mid-drive, escalated with the
three-section decision packet, and completed after `factory escalate <task>` —
the packet's resume path in practice. Live runs also forced three fixes: stop
was only consumed between ticks (watcher fix), budget caps were tuned to the
first measured task (250K tokens did not fit one docs task plus one crash), and
planning dedup keys now carry the task id (`dedup_key` is globally UNIQUE, so
the second task ever collided with the first). Daemon image/operations:
`make daemon`, `make cli ARGS='status'`, GitHub token mounted read-only at
`/run/secrets/github_token` (compose), DB on the `factory-home` volume.

Status 2026-12-01: **M3 exit met** — the daemon now verifies every PR head against
the 8A contracts. `factory-github` observes CI for the head SHA (the fine-grained
PAT is denied the Checks API, so `list_check_runs` reads the Actions jobs API
`actions/runs?head_sha` + `actions/runs/{id}/jobs`, whose job names are exactly the
registry `required_checks`); `factory-verify` consolidates reviewer verdicts (dedupe
`head_sha:file:class:line`, class/severity classification, the `blocks()` rule) into
the single `merge_ready` predicate; `factory-orchestrator` watches one frozen SHA
through bounded loops (CI fix ≤5 reruns with `ci_repro` replay, review rounds ≤3) and
posts a merge-ready comment; `factory status` renders the same predicate the daemon
gates on; a PR-Agent advisory pass runs on every factory PR (inline suggestions, never
a verdict). A human merges (branch protection makes the agent token physically unable).

Live exit run 1 (seeded CI failure): a human pushed an unmapped
`GET /ops/uptime` route to DiscordMod master (reddening the AGENT.MD §10 floorplan
gate); task 4 planned it (Tier 1 docs), synced `floorplan/floorplan.html` +
`architecture.json`, opened exactly one PR
([DiscordMod#19](https://github.com/Ajohnson-1/DiscordMod/pull/19)) whose CI went
green, the correctness reviewer approved that head, and the task presented
`merge_ready` — Tier 1 requires only one reviewer (8A §6). No duplicate PRs; replay
== projection (no ANOMALY). Merged PRs #17/#18, left as stale `PrOpen` rows by M2,
closed via the merge observer (`factory escalate` resumed them out of a mis-park, and
the new observe-merge-first routing replayed the canonical closeout to `Merged`).
Five defects the live runs exposed were each fixed with a unit test: CI via the
Actions API; `merged` DERIVED from `merged_at` (the PR-list shape has no `merged`
bool); the merge observer runs BEFORE the budget-gated review dispatch (a PR a human
already merged closes, never gets budget-escalated); `merge_ready` gates on the
TIER-AWARE required-reviewer set, so a Tier 1 head can actually present; and
`factory status` aggregates approvals through the tested store predicate instead of a
`false`-seeded fold.

Live exit run 2 (seeded security finding, Tier 2): task 5 appended
`FALLBACK_ADMIN_TOKEN: &str = "ghp_16Cfa8KzSampleToken9Xy7Zq"` + `admin_token()` to
`backend/src/api/auth.rs` — the API gate file, and a credential-shaped literal in
diff. Its event log is the milestone's densest proof because every leg fired for
real: crash recovery mid-implementation (`lease_expired` → `agent_run_interrupted`
→ re-dispatch); CI red on head `c04df8ae` (floorplan gate) → fix batch → the fix
touched `floorplan/*`, outside the approved plan's scope → `scope_drift_detected` →
plan v6 → human re-approval (8A §4 exercised unprompted); new head `f5e2cb47` CI
green → review round: correctness APPROVED (two minor non-blocking suggestions),
security did NOT approve — finding `auth.rs:42`, class `security`, severity
`human_question` ("Credential-shaped secret literal committed in the API gate
file… almost certainly synthetic"), which is exactly what §5 demands the reviewer
do when a machine trigger fires. Three `security_escalations` rows (mechanical
`secret_in_diff`, reviewer finding, reviewer escalation) → `findings_consolidated`
(blocking=1) → `escalated(security_finding)`; the packet and findings digest posted
on PR #20 — a security finding never enters the silent fix loop. The resolution
surface then proved itself too: `factory ack 5` acked all three and appended
`EscalationResume`; the daemon resumed from `ChecksAndReview`, and the next
required step (a round-2 dispatch, since Tier 2's required set still wanted a
security approval on that head) hit the M2 budget gate — `budget_exhausted(tokens:
2,505,850 ≥ Tier 2 cap)` after 4 implementer runs, 3 fix batches, 2 plan versions
and 2 reviewer rounds — parking the task on a second packet (`factory escalate 5`).
Exit criterion met: a packet a human can act on, with every transition in the
append-only log. PR-Agent's advisory pass reviewed #20 alongside, never gating.

Status 2026-12-01: **M4 exit met** — the sandbox policy is mechanical and the
production launch path runs through it. `TaskSpec` v2 carries `egress`
(destination + source tag `registry`|`runtime_llm`) and `token_file`; every task
container joins `factory-task-net` (172.30.0.0/16) and is policed by a
deny-by-default nftables chain (`FACTORY-Egress`, iptables-nft, hooked at
`DOCKER-USER` position 1 by the daemon's host-netns `CAP_NET_ADMIN`): established
+ container DNS + the *resolved IPv4 addresses* of the github baseline, the
registry's crates.io/static.crates.io, and the single runtime LLM endpoint, then
DROP. The ordering is fail-closed — chain sync happens before the container
joins, and a resolution failure refuses the launch (live artifact: task 6 sits
`Planning` with an unstarted run after raw.githubusercontent's AAAA records hit
the ip-family wall; resolution is now IPv4-only). Credentials: every implementer
launch mints a per-launch 0400 file (a copy of the repo-scoped PAT — fine-grained
PATs cannot self-mint, 11A §5 deviation note) mounted read-only at
`/run/secrets/task_token`, TTL capped at the tier budget, revoked at every flow
return, park, lease re-claim, and daemon boot (`boot revoke`), file deleted;
`DockerSandbox::run` refuses a token bind that is not a regular file (exit-run
live-caught dockerd fabricating a directory when the daemon's container-$HOME
default mistargeted the tokens dir — compose now pins the path-identical
`FACTORY_TOKENS_DIR`). Protected paths: the flow gate runs after scope-drift and
before push — in-scope undeclared touches append
`ProtectedPathsUndeclared` (back to `AwaitingPlanApproval`), drift∩protected
forces a Tier 3 delta declaring the paths; the PR is never pushed, so an
unauthorized protected touch never becomes a PR. Two CI re-checks judge the same
discipline outside the daemon, against the **base commit's** policy file
(`scripts/check_pr_policy.py` + `recheck.yml` here; DiscordMod carries the twin
judge + `factory-policy` job, PRs #22/#24). `factory takeover <task>` parks a
task and releases the lease for human worktree edits; `factory resume` hands it
back. Trace secret redaction runs BEFORE store insert (`redact` on the JSONL
stream, values from the registry secret inventory + every minted token value),
with boot-time retention purge of `Interrupted`/`Cancelled` traces. `factory
status` now prints each task's *effective* `TaskSpec` (env values masked; the
token value is structurally unserializable — it never enters the spec at all).
Workspace gates: 238 tests green, clippy `-D warnings` clean. The two exit-proof
runs are recorded verbatim in `docs/m4-exit-runs.md`: an agent-side shell inside
the live task-7/9 containers saw no `/home`, no `/root/.ssh`, no docker socket,
no `/var/lib/factory`, zero credential-shaped env names, and could not reach
example.com / pypi.org / host LAN ports while github, crates.io, and the LLM
endpoint answered; and a human takeover commit touching `deploy/**` on
DiscordMod sat rejected — no PR existed (`GET pulls/25` → 404) until the
Tier 3 delta authorizing it was approved. The re-check backstops dogfooded
themselves and are merged: DiscordMod #22 (judge files), #24 (`factory-policy`
job green on its own protected `ci.yml` diff — declared in the body), factory
#1 (`policy-recheck` success on a protected `Makefile` diff). Task 7 shipped
through the loop as #21 → trunk `9a12769`. `[settings] self_modification`
flipped in the exit-run commit.

Status 2026-12-03: **M5 exit met** — a factory PR to the factory repo
went through the factory itself end-to-end, and deploy ownership returned.
Maintainability reviewer shipped as a third review domain (`FindingClass`
→ tier gating in `factory-verify`; Tier-2/3 gate on it, Tier-1 runs
correctness-only — the dispatch set is `DispatchReviewers { roles: [...] }`
from the registry's `[[repos.reviewers]]`). Self-modification closed the
loop live: task 10 ("document `factory deploy` in README.md", Tier 1)
planned, implemented, hit every guard on the way, and landed as factory#4
(merged as `2819b0c`) with `policy-recheck` green on its head; 13A §5 held
— the merge itself stayed human-triggered, the daemon transcribed it via
`merged_closeout` after `factory escalate`. The run's six live incidents
(disk-full host burning docker-125 launches as agent failures, budget
re-escalation dedup collision, post-run budget gate stranding finished
work, octocrab swallowing API error causes, planner tokens absent from
`usage`, reviewer dispatch counted against a lifecycle-blind invocation
cap) each got a fix or a recorded follow-up; budget caps were recalibrated
twice against measured spend (5/10/20M tokens, 12/24/36 invocations — the
local endpoint measures ~1.2M tokens for one clean docs run including
re-sent context). Outcome watching: merged PRs are probed daily for 7 days
(`OutcomeRegression` event, `detect_outcome_regression` over post-merge
commits vs changed files; the observer now skips the historical synthetic
`pr_number: 0` that poisoned task 9's log). Deploy ownership:
`factory-deploy` crate + `factory deploy <repo> <stage>`
(build/deploy/rollback/verify/self; docker-ssh + self drivers,
fail-closed `DEPLOY_HOST`, append-only `.deploy-history`). Laya:
`factory export laya` → per-task JSONL dataset; `scripts/judge_laya.py`
scored 10/10 live tasks against the sidecar (typed risk decisions, all
`borderline`, 1.65–2.00/4; `quality`/`plan_accuracy` blank — no external
chat judge on this host, recorded, not faked). Cybernetic carry-overs
A2–A8/C2–C6 landed with the `factory-eval` service running bad-tide
cases. Workspace gates: 425 tests green, clippy `-D warnings` clean. The
exit runs are recorded verbatim in `docs/m5-exit-runs.md`; the branch
shipped as factory#3.

## 7. Cutover order

1. M0–M1 in this checkout on a fresh `master` (history kept; Node tree removed in one commit at M0 exit).
2. Old artifacts (`config/factory-repos.json`, scripts/, tests/, package*.json, docs/factory*.md) deleted at M0 exit — nothing imports them, nothing is running.
3. Factory daemon container joins the docker host at M2 (same supervision pattern as the discordmod stack).
4. discord-bot prod keeps its existing containers; deploy ownership returns at M5, not before.
