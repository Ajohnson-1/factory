<!-- factory task 48 · plan-hash 1dcc5b014199f8d3dac4dc552131ddcd7e956fa9e5463e4ce1f0034011b64686 · tier Tier3 -->

# Add a black-box user-testing validator role to review rounds

## Plan

# Add a black-box user-testing validator role to review rounds

Closes gap **P1.3** of `research/software-factory-talk-gap-report-2026-12-14.md`: nothing drives the running app; visual evidence never gates (`crates/factory-agent/src/lib.rs:703-707`); `prompts/qa.md` is dead board-era text with no QA role (`grep user-test` across `crates/ prompts/ config/ docs/ scripts/`: zero hits). Minimal first slice: a **user-testing** validator that builds the app at the round's frozen head SHA, drives its real interface without reading source, and checks behavior against the plan's acceptance criteria — wired into the review round as a real reviewer for **one repo (discordmod, the only registered web-service shape)** first. `merge_ready` is not weakened: `factory-verify` is untouched, byte-for-byte; the predicate gains one more required approval for the opted-in repo.

## Memory applied

Trilium searched before planning (`notes/factory/`: m3/m4 contracts + handoffs; `notes/DiscordMod/`; `omp-memory/` mirror): no prior user-testing design or DiscordMod headless-start facts exist — this plan is the first design, and the gap report is the sole source. DiscordMod's backend startup behavior without Discord credentials is **not verifiable from this repo** (its source is not mounted here); the design makes that an honest runtime outcome, not a hidden assumption (see Risks).

## Design

### 1. The role rides the existing reviewer machinery — no new pipeline

New `AgentRole::UserTester` (wire name `"user-testing"`, prompt `prompts/user-testing.md`). It reuses, unchanged:

- the **`ReviewerVerdict` schema** (`status: approve|changes|escalate`, findings, `head_sha` echo, lenient `tier_raise`) — `parse_reviewer`/`reviewer_findings` already validate and bind any reviewer name;
- **run-row bookkeeping** (`start_run`/`finish_run`; role is free TEXT, no CHECK constraint), **verdict/findings rows** (`record_verdict`, `insert_finding` — name-keyed), the **budget gate**, **interrupted≠failed re-dispatch**, **consolidation/dedup/escalation routing** (`consolidate_round`, `security_triggers`, escalate triggers);
- **no new `TaskEvent`, no new `TaskState`, no change to `state::apply`** — the round lifecycle (`ReviewStarted` → verdicts → `FindingsConsolidated`) is untouched.

### 2. Wiring: registry-driven required reviewer for one repo

`required_roles` (review.rs:1020) already derives the round's role set from `cfg.reviewers` via `AgentRole::from_name`, truncating to the first entry at Tier 1. Adding `"user-testing"` **last** in discordmod's `reviewers` list (`config/repos.toml:53`) therefore:

- makes it a **required approval at Tier 2/3** for discordmod heads (`reviewers_approved` + `present_ready` consume the same `required_roles`);
- leaves **Tier 1 unchanged** (`truncate(1)` keeps correctness-first);
- leaves **every other repo unchanged** (factory, discord-bot lists untouched).

**"Without weakening merge_ready" mechanically:** `MergeReadiness::ready()` and `readiness()` (factory-verify) are not edited; every incumbent condition (plan approval for head, CI green, all required approvals, zero open blocking, zero pending security escalations) still gates exactly as before. For discordmod the predicate becomes strictly stronger — a fourth SHA-bound approval is required. A user-tester that cannot produce a verdict blocks merge like any unavailable required reviewer — the 8A §3 documented semantics ("a missing verdict is not an approval"), escape hatch = human registry edit. Nothing degrades a gap into a pass.

### 3. Launch shape: reviewer-like, build-capable

New `user_tester_launch` in review.rs, mirroring `reviewer_launch` (review.rs:1557) with the build deltas:

| Field | Value | Why |
|---|---|---|
| worktree | frozen head, **read-only** at `/work` | `prepare_worktree` already detaches at the round SHA; the tester changes nothing |
| mounts | `agent_mounts` + `checkout_store_mounts(cfg, task_id, false)` | git identity for `rev-parse`/`diff` sanity; **no** review-guide mount (black-box role; the guide is a code-doc map) |
| cache volumes | `cargo_caches(cfg, true)` (registry + `/tmp/omp-target`) | builds write only to the target volume; `agent_env` already sets `CARGO_TARGET_DIR=/tmp/omp-target` |
| network/egress | `GithubOnly`; `llm_egress` + `registry_egress(cfg)` (crates.io + Trilium) | same list the implementer rides; loopback app traffic needs no egress |
| credentials | none | task containers carry none (2026-12-11 audit); the app runs with zero secrets |
| container_name | `factory-task<id>-user-testing-<attempt>` | existing convention; cancel handle + trace stem |

Requires two **visibility-only** widenings in flow.rs: `cargo_caches` (flow.rs:591) and `registry_egress` (flow.rs:700) `fn` → `pub(crate) fn` (single-source pattern, M4-review nit 23 — no re-inlined literals).

A new shared branch `role_launch_and_prompt(...)` in review.rs maps `AgentRole` → `(OmpLaunch, prompt)`: `UserTester` → the two new builders; everything else → today's `reviewer_launch`/`reviewer_prompt`. **Both** call sites (`dispatch_round` review.rs:1124-1133, `spot_audit_pass` review.rs:1494-1503 — the spot walk iterates `cfg.reviewers`, worker.rs:2472) route through it, so the spot audit can never hand the user tester a code-reviewer-shaped container.

### 4. The prompt: operate the app, never read the source

New `prompts/user-testing.md` (modeled on `prompts/correctness.md`'s contract shape):

- **Inputs**: frozen SHA + `/work` read-only at it; tier; plan body + acceptance criteria (the constraint block from `user_tester_prompt`); `head_sha` echo mandatory (parse enforces, 8A §1.4).
- **Procedure**: (1) build the app from `/work` using the repo's own **build/run instructions only** (README, Dockerfile, Makefile, deploy docs) — toolchain commands run directly; there is no docker inside the container; cargo uses `--locked` (worktree is RO; artifacts land only in `CARGO_TARGET_DIR`). (2) Start it on loopback with minimal env — the container carries no secrets. (3) Probe liveness. (4) Walk **every** acceptance criterion against observed behavior through the real interface (HTTP requests to the API/admin UI, CLI invocation, etc.). (5) Verdict.
- **Black-box rule**: never read the application's source code (implementation, tests, migrations) — behavior evidence comes only from the running app. Build/run instructions are not source. **Enforcement this slice: prompt + trace audit** — every tool call is in the redacted trace, so a human/spot audit can verify; mechanical no-source-mount (prebuilt-artifact split) is recorded follow-up hardening, not this PR.
- **Verdict rules (anti-cheat core)**: `approve` only when every criterion is confirmed by observed behavior **and** the app was actually built and driven; observed behavioral defect → `changes` + `blocking_defect` finding (`file`/`line` 0 = whole-app, rationale = observed vs criterion); app **cannot** be built/started in-container (needs credentials, external services, host facts) → `changes` + `human_question` finding naming exactly what is missing — never approve without evidence, never silently pass; `escalate`/`tier_raise` vocabulary unchanged.
- **Evidence**: `summary` must list the build command + result, the start command + port, and the per-criterion observation.

`user_tester_prompt` (orchestrator constraint block) carries: frozen SHA, RO-worktree + build-target note, echo requirement, tier, plan body + criteria (`parse_acceptance_criteria`) — and deliberately **not** the diff-review/review-guide lines `reviewer_prompt` adds.

### 5. Retire the dead legacy

Delete `prompts/qa.md` (board-era Trello prompt; referenced nowhere but `prompts/README.md:26`'s legacy row; `from_name("qa") == None` stays pinned at lib.rs:1241). `prompts/README.md` role table: drop the Test/QA row, add `| User-testing | user-testing.md | active (P1.3 slice; discordmod opt-in) |`.

### 6. Honest-facts updates in the same change (AGENTS.md rule)

- `docs/specs/8A-verification-contracts.md` §6 (lines ~190-193): reviewer domains gain `user-testing` — registry opt-in per entry, Tier 1 unaffected, 8A §3 unavailable-reviewer semantics apply.
- `crates/factory-core/src/repo.rs:87-91`: `reviewers` field doc comment lists the new name.
- `crates/factory-store/src/sqlite.rs`: `overhead_stats` CASE lists (1264-1269) gain `'user-testing'` (verification bucket — the doc table at 1245-1251 explicitly anticipates new roles landing there until classified) + one doc-table row.

## Round flow with the new role

```mermaid
flowchart TD
  CI[CI green at frozen head] --> RS[ReviewStarted]
  RS --> DR[dispatch_round]
  DR --> C[correctness]
  DR --> S[security]
  DR --> M[maintainability]
  DR --> U["user-testing (new)<br/>build + start + drive, no source reads"]
  U -. loopback, no secrets .-> APP[(app at frozen SHA)]
  C & S & M & U --> V[verdict rows + findings<br/>frozen head_sha]
  V --> CR[consolidate_round — unchanged]
  CR --> PR[present_ready — readiness() unchanged;<br/>discordmod now needs 4 approvals]
  SA[spot audit walk] -. same role_launch_and_prompt branch .-> U
```

## Files to change

| File | Change |
|---|---|
| `crates/factory-agent/src/lib.rs` | `AgentRole::UserTester` variant; `from_name("user-testing")`; `prompt_file() = "user-testing.md"`; tests |
| `crates/factory-orchestrator/src/flow.rs` | `cargo_caches`, `registry_egress` → `pub(crate)` (visibility only; doc note that the user tester rides `registry_egress`) |
| `crates/factory-orchestrator/src/review.rs` | `user_tester_launch`, `user_tester_prompt`, shared `role_launch_and_prompt` branch wired into `dispatch_round` + `spot_audit_pass`; tests |
| `crates/factory-store/src/sqlite.rs` | `overhead_stats` SQL + doc table + test |
| `crates/factory-core/src/repo.rs` | `reviewers` doc comment |
| `config/repos.toml` | discordmod `reviewers` gains `"user-testing"` (last) + opt-in/opt-out comment |
| `prompts/user-testing.md` | new role spec |
| `prompts/qa.md` | **deleted** |
| `prompts/README.md` | role table row |
| `docs/specs/8A-verification-contracts.md` | §6 reviewer-domains sentence |

**Not touched** (evidence the predicate is unweakened): `crates/factory-verify/**`, `crates/factory-core/src/{state,event}.rs`, `crates/factory-exec/**`, `worker.rs`, `scripts/**`, `compose.yaml`, `Makefile`, `Dockerfile`.

## Tests (in-container, `make test`)

- **factory-agent**: extend the `from_name` pin (lib.rs:1224 block) with `"user-testing"`; pin `UserTester::prompt_file()`; a `parse_reviewer` test for a user-testing verdict carrying a `human_question` finding (mirror `parse_reviewer_maintainability_class_accepted`, lib.rs:1151).
- **review.rs** (mirror the M5 maintainability test pair at 3260/3326): quad-registry fixture `["correctness", "security", "maintainability", "user-testing"]` — (a) `required_roles` Tier 2 = all four in order, Tier 1 = `["correctness"]` (truncate-first preserved), pending set shrinks exactly per verdict row; (b) `merge_ready_waits_for_the_user_testing_approval`: correctness+security approved, user-testing missing → `reviewers_approved(required)` false and `readiness(...).ready()` false; recording the user-testing approval for the frozen head flips both; (c) `user_tester_launch` shape: RO worktree, both cache volumes, registry+llm egress, no review-guide mount, no credential-shaped env, container-name convention; (d) `user_tester_prompt` over a fixture prompts dir: frozen-SHA constraint, echo requirement, criteria block present; diff-review and review-guide lines absent.
- **sqlite.rs**: extend `overhead_stats_buckets_roles_by_exact_production_names` (4503) — `finish("user-testing", Some(n))` lands in the verification bucket.
- Existing factory-verify/state/consolidation tests pass **unmodified** — they are the regression proof that merge semantics did not move.

## Verification evidence plan

1. `make test` (in-container `cargo test --workspace`) green — the standing contract (AGENTS.md iron rule 5); `make clippy` + `make fmt` clean (CI gates run them anyway).
2. `config/repos.toml` parses and discordmod carries the new reviewer: one-shot `tomllib` parse in the runner container (or `make eval` env mode, which re-runs the registry check).
3. PR-body `Protected paths:` marker declares all six matched globs → the `policy-recheck` CI job passes (check_pr_policy.py semantics: every matched pattern must be declared).
4. Post-merge observation (operator, outside this PR): the first discordmod Tier 2/3 round shows a `user-testing` verdict row + trace; if the app cannot start without credentials, the `human_question` finding fires — the designed honest outcome, resolved by a registry/recipe follow-up.

## Assumptions (approval gate reviews these)

1. **First repo shape = discordmod**: the only registered web-service (axum HTTP API + admin UI, curl-able on loopback; cargo caches + crates.io egress already provisioned). `discord-bot`/`factory` interfaces are Discord-the-network / the daemon itself — not container-drivable without secrets; they opt in later, by registry edit only.
2. **Gating, not advisory**: the gap's complaint is that evidence "never gates"; an advisory pass (pr-agent shape) would leave it open. Gating inherits 8A §3's documented unavailable-reviewer semantics; the human escape hatch is the registry. The pr-agent advisory path is untouched.
3. **Black-box enforcement is prompt + trace audit this slice**; the mechanical no-source-mount split (orchestrator prebuilds into a volume, tester container mounts only artifacts) is the recorded hardening follow-up.
4. **Wire name `user-testing`**, prompt `prompts/user-testing.md`; the dead `qa.md` is deleted, not repurposed (Trello-era vocabulary; nothing references it).
5. **Spot audit includes the role** via the shared branch — structural parity with the round; cost note: an audited merge re-runs the user test once, informational only (audit writes never gate).
6. Rollout is the existing deploy path: the role goes live when the daemon reads the new prompts + registry (`/opt/factory/prompts`, `/opt/factory/config/repos.toml` bake via `make image`, or self-deploy per docs/deploy-host.md); the per-tick registry re-read makes it live within one poll after delivery.

## Out of scope (explicit)

- Enabling the role on other repos or other app shapes (CLI/bot).
- Browser/computer-use driving — curl/CLI driving of the real interface is this slice's operational surface for a web-service shape.
- Mechanical source-read prohibition (see assumption 3).
- A per-repo user-test recipe field in `RepoConfig` — the tester derives build/run facts from the repo's own instructions at runtime; add the field only if the first live run shows the derivation failing.
- `docs/onboarding/discordmod.md` notes — add after the first live run proves what actually starts.
- `effective_spec` preview — documented first-dispatch identity; unchanged.

## Risks and mitigations

- **DiscordMod backend may not start without Discord credentials** (unverifiable from this repo — its source is not mounted here; `discord` is a default feature). Mitigation: the prompt's honest-block path files `human_question` naming the missing piece — no silent pass, no fabricated approve; operator resolves via registry/recipe follow-up. The role's absence blocks merge rather than bypassing it (8A §3), so the failure mode is loud, not quiet.
- **Cold build cost**: the target volume is shared with checks/implementer (warm for active repos); a cold first build is bounded by `AGENT_TIMEOUT_SECS` (6 h).
- **Cross-task serialization**: concurrent user-testers on one repo block on the cargo target-dir lock (bounded, same as today's check/implementer builds).
- **Round-budget pressure**: a user-test `changes` verdict with blocking findings routes through the existing single fix batch + `MAX_REVIEW_ROUNDS = 3` cap → escalation; no new loop semantics.

## Scope

- `config/repos.toml`
- `crates/factory-agent/src/lib.rs`
- `crates/factory-orchestrator/src/review.rs`
- `crates/factory-orchestrator/src/flow.rs`
- `crates/factory-store/src/sqlite.rs`
- `crates/factory-core/src/repo.rs`
- `prompts/user-testing.md`
- `prompts/qa.md`
- `prompts/README.md`
- `docs/specs/8A-verification-contracts.md`

## Protected paths declared

- `config/repos.toml`
- `crates/factory-agent/**`
- `crates/factory-orchestrator/**`
- `crates/factory-store/**`
- `crates/factory-core/**`
- `docs/specs/**`

## Acceptance criteria

- make test (in-container cargo test --workspace) is green, including the new factory-agent, review.rs, and sqlite.rs tests; make clippy and make fmt clean
- AgentRole::from_name("user-testing") resolves to the new UserTester variant and prompt_file() returns "user-testing.md" — pinned by factory-agent tests
- prompts/user-testing.md exists with the black-box role spec (build→start→drive→walk-criteria→verdict, approve-requires-observed-behavior, human_question honest-block rule); prompts/qa.md is deleted; prompts/README.md role table lists the active role and no longer lists qa.md
- In a registry listing user-testing last, required_roles returns it at Tier 2/3 and excludes it at Tier 1 (truncate keeps correctness first) — pinned by review.rs tests
- Gate test: with correctness+security approvals recorded for a frozen head and user-testing missing, reviewers_approved(required) is false and readiness(...).ready() is false; recording the user-testing approval for that head flips both true — with factory-verify untouched and all existing readiness/state tests passing unmodified
- user_tester_launch yields a read-only worktree, both cargo cache volumes, registry+llm egress, no review-guide mount, and no credential-shaped env; user_tester_prompt carries the frozen-SHA constraint, head_sha echo requirement, and acceptance-criteria block while omitting diff-review/review-guide lines — both pinned by tests
- overhead_stats counts the role string 'user-testing' in the verification bucket — pinned by the extended sqlite.rs bucketing test
- config/repos.toml parses (tomllib) and the discordmod reviewers list ends with "user-testing"; the factory and discord-bot reviewer lists are unchanged
- docs/specs/8A §6, the repo.rs reviewers doc comment, and the sqlite.rs overhead_stats doc table all name the user-testing domain
- The PR body declares all six matched protected patterns (config/repos.toml, crates/factory-core/**, crates/factory-orchestrator/**, crates/factory-store/**, docs/specs/**, crates/factory-agent/**) under the Protected paths: marker so the policy-recheck CI job passes

## Scope extension (approved drift)

- `pr-assets/user-testing-role/user-testing-round.svg`

