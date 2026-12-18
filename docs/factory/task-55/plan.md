<!-- factory task 55 · plan-hash ed5021e5bd925748ce81eede4ec4ed3b4204dc8c2803b4ed3d75753b135dca43 · tier Tier3 -->

# Bind plan criteria to orchestrator-executed evidence checks

## Plan

# Bind plan criteria to orchestrator-executed evidence checks

Closes gap 6 (P2.6) of `research/software-factory-talk-gap-report-2026-12-14.md`: acceptance criteria are verified only as prose judged by LLM reviewers. This slice adds **structured per-criterion command checks, executed by orchestrator code against the pushed head, recorded as an explicit criterion-evidence record** — without touching the `merge_ready` predicate or any SHA-bound gate.

## Context (verified in tree)

- Criteria are prose: `parse_acceptance_criteria(&plan.body)` (`crates/factory-orchestrator/src/flow.rs:2454`) renders them into reviewer prompts (`crates/factory-orchestrator/src/review.rs:1627`) and they ride in the `## Acceptance criteria` section of the hash-bound plan body (`assemble_plan_md`, `flow.rs:264`). The `plan_versions.acceptance_criteria` column is a write-only denormalized copy (only `insert_plan_version` writes it; no reader).
- `MergeReadiness::ready()` (`crates/factory-verify/src/lib.rs:20-44`) = plan approval ∧ CI green ∧ reviewer approvals ∧ zero blocking findings ∧ zero pending security acks — all for the head SHA; nothing consults criteria (`docs/specs/8A §3`).
- The machinery to execute bound checks already exists: `check_spec` + `DockerSandbox` + `run_checks` (`flow.rs:864/1040`) run registry commands in the check sandbox (env allowlist, no credential, registry-only egress, `CHECK_TIMEOUT_SECS` argv timeout). The observation-store pattern exists too: `check_states` ("latest observed state … the poller overwrites", `crates/factory-store/src/sqlite.rs`).
- Precedent for "instrument, not gate": 8A §4 (M6 P2) — "a board-level number must not park a task that did nothing wrong"; the drift rate informs, the mechanical gate is `plan::scope_drift`. AGENTS.md iron rule 5: tests are the contract, in-container via `make test`.

## Design

Minimal slice = **evidence record**, not predicate change. The task allows "merge readiness OR an explicit criterion-evidence record"; the record is chosen because gating is a human policy decision (what does satisfaction mean for prose criteria without commands? vacuous pass forces check-less criteria; hard pass forces machine-checkable criteria — both park tasks differently), while the record closes the mechanical binding the gap names: command ran, exit code, output tail, for this exact head.

```mermaid
flowchart TD
    P["planner verdict<br/>criterion_checks: [{criterion, command}]"] --> A["assemble_plan_md<br/>## Criterion checks section<br/>rides inside the hash-bound body"]
    A --> H["human approves plan hash<br/>approval covers the exact commands"]
    H --> D["drive_implementation"]
    D --> C["implementer + check-fixer loop<br/>(registered checks, unchanged)"]
    C --> CG["commit_all — head pinned"]
    CG --> G{"drift / protected /<br/>secret gates"}
    G -->|pass| R["run_criterion_checks<br/>check sandbox per bound check<br/>head = head_before_push"]
    R --> S[("criterion_checks table<br/>task × head × criterion<br/>pass/fail/error + exit + tail")]
    R --> PUSH["push → PR (unchanged)"]
    S --> RV["reviewer prompt<br/>evidence for the frozen SHA"]
    S --> ST["factory status (print_gate)"]
    S -.->|"this slice: record only"| MR["merge_ready — UNCHANGED"]
```

### 1. Verdict contract (`crates/factory-agent`, `crates/factory-core`)

- New shared type `CriterionCheck { criterion: String, command: String }` in a new `crates/factory-core/src/criterion.rs` (factory-core is the shared vocabulary crate — `factory-agent`, `factory-orchestrator`, `factory-store` all depend on it; `factory-store` must NOT depend on `factory-agent`). Derives match `PlanVersion` (`Debug, Clone, PartialEq, Eq, Serialize, Deserialize`). Also there: the pure `criterion_status(exit_code: i32) -> &'static str` mapping (0 → `"pass"`, else `"fail"`; launch/exec errors become `"error"` at the call site).
- `PlannerVerdict` (`crates/factory-agent/src/lib.rs:670`) gains `#[serde(default)] pub criterion_checks: Option<Vec<CriterionCheck>>`. Unknown-field leniency already exists; verdicts without the field parse exactly as today (`None`). Malformed entries (missing `criterion`/`command`) fail `parse_planner` like any verdict shape error — the verdict contract is machine-checked.
- `prompts/planner.md` output contract documents `criterion_checks` with guidance: bind a command only to a criterion that a deterministic command can verify (tests, `grep`, CLI invocations, `test -f` — observable assertions expressed as commands); the command runs in the repo's check sandbox against the worktree (no credential, registry egress only, bounded timeout); the plan is hash-approved, so the human sees the exact commands pre-implementation; criteria that cannot be command-verified stay prose without a check. `criterion` text MUST copy the acceptance criterion verbatim (matching is trimmed exact-text; the execution side drops unbound checks).
- `prompts/implementer.md`: one sentence — the plan's "## Criterion checks" section lists commands the orchestrator executes against the committed tree; write code that makes them pass (failing-then-green discipline).

### 2. Plan body — approval covers the commands (`flow.rs`)

- `assemble_plan_md` gains a `criterion_checks: &[CriterionCheck]` parameter; after `## Acceptance criteria` it renders, when non-empty:
  ```
  ## Criterion checks

  - <criterion text>
    check: <command>
  ```
  Empty/multi-line-command entries are dropped deterministically inside assembly (visuals precedent: invalid claims dropped, never fail the stage; the human sees the assembled body at approval, so the drop is visible in the approval surface). Zero checks → **no section → body byte-identical to today** → hash-compatible with existing rows and the existing assembly tests.
- Rationale (mirrors protected-decls riding in the body for the CI judge, `flow.rs:305-330`): the orchestrator will execute these commands, so the commands must ride inside the hash — approving the plan approves exactly what runs.
- `parse_criterion_checks(body) -> Vec<CriterionCheck>`: line-based twin of `parse_acceptance_criteria` (inside `## Criterion checks`: a `- ` line opens an entry, a following `  check: ` line carries the command). `parse_acceptance_criteria` is untouched (the new `## ` heading terminates the criteria section). `extend_plan_md`/`extend_plan_md_protected` append after the body — the section survives delta bodies intact (pinned by test).
- `planner_once` passes `verdict.criterion_checks` into `assemble_plan_md` and the new `PlannerCycle::Plan { criterion_checks, .. }` field. The existing guard (`scope_paths`/`acceptance_criteria` non-empty, `flow.rs:2589`) is unchanged; checks are optional. The exhaustive match arm at `flow.rs:2721` and the `..`-arm at `worker.rs:428` are the only pattern sites (compiler-enforced updates).

### 3. Execution (`flow.rs`, `drive_implementation`)

- New `run_criterion_checks(cfg, task_id, worktree, head_sha, checks, criteria, store, launched, out)`:
  - **Binding validation first** (the realistic LLM failure mode): a check whose trimmed `criterion` text matches no plan acceptance criterion, or whose command is empty/multi-line, is **dropped with a warning on `out`** — identical pattern to `collect_visuals` (`flow.rs:2396`). The body still carries what the verdict declared (approved words are never rewritten); the execution side judges binding.
  - Each bound check runs via `check_spec(cfg, task_id, worktree, cfg.checks.len() + cfg.ci_repro.len() + i, &command)` + `DockerSandbox::run` — the exact registry-check enforcement surface (env allowlist, no credential, registry-only egress, `timeout -k 60s CHECK_TIMEOUT_SECS`, `bash -c`). Container indices sit past the ci_repro band; drives are sequential, so no name collision (the ci_repro path already reuses indices across phases).
  - Result mapping: exit 0 → `pass`; non-zero → `fail`; `DockerSandbox::run` error → `error` row (recorded, warning on `out`, continue — evidence never kills the drive; by this point registered checks have already proven the sandbox launches). `output_tail` = `tail_str` of stdout+stderr, `CHECK_TAIL_BYTES` (8 KiB).
  - **Insertion point**: after the pre-push secret gate passes, immediately before `push_branch` (`flow.rs:~1817`), with `head_sha = head_before_push` — the exact SHA the push carries. Running post-gates means checks only ever run on trees that are actually pushed; a drift/secret parking leaves no rows for a head that never ships.
  - **Failure changes nothing**: no state transition, no fix-batch feeding, no push refusal. Instrument, not gate (8A §4 M6 P2 precedent). Gating merge on criterion satisfaction is explicitly deferred (Assumptions #1).
  - Replay-safe: `INSERT OR REPLACE` keyed `(task, head, criterion)` — a crashed-then-resumed drive re-runs and overwrites (12A recovery pattern; no new event, no migration).

### 4. Record (`crates/factory-store/src/sqlite.rs`)

- New DDL constant + added to the `Store::open` batch (additive `CREATE TABLE IF NOT EXISTS`; no migration path needed):
  ```sql
  CREATE TABLE IF NOT EXISTS criterion_checks (
      task_id     INTEGER NOT NULL,
      head_sha    TEXT    NOT NULL,
      criterion   TEXT    NOT NULL,
      command     TEXT    NOT NULL,
      status      TEXT    NOT NULL,             -- pass | fail | error
      exit_code   INTEGER,
      output_tail TEXT    NOT NULL DEFAULT '',
      ran_at      TEXT    NOT NULL,
      PRIMARY KEY (task_id, head_sha, criterion)
  );
  ```
- `CriterionResult` row type follows the `PlanRow`/`CheckObservation` convention (store-local). Methods: `record_criterion_check(...)` (upsert), `criterion_results(task_id, head_sha) -> Vec<CriterionResult>` (ordered). Duplicate criterion text collapses to one row (PK); planner guidance already forbids duplicates.

### 5. Reviewer visibility (`review.rs`) — closes the report's named surface

- New helper `criterion_evidence_block(store, task_id, sha, plan_body) -> Result<String>` (in `flow.rs` beside the parse fns, `pub(crate)`): no declared checks → `""` (prompt byte-identical to today); otherwise renders each declared check with its recorded result for **this exact SHA**: `PASS/FAIL/ERROR` + exit code + `ran_at` + tail excerpt; declared-but-unrecorded for this SHA renders an explicit "no orchestrator record for this SHA" line — blindness is announced, never dressed as satisfaction (drift-warn precedent, 8A §4).
- `reviewer_prompt` gains a `criterion_evidence: &str` parameter rendered under the existing `## Acceptance criteria` block (keeps `review.rs:1627` behavior and adds the mechanical evidence beside it). Both call sites (`review.rs:1133` dispatch loop, `review.rs:1503` single-shot path) compute the block once from store+plan+sha.

### 6. Operator visibility (`crates/factory-cli/src/main.rs`)

- `print_gate` (the gate-render block at `main.rs:966`, beside the `pending security acks` line): when `criterion_results(row.id, sha)` is non-empty, print `criterion checks: N/M passed` plus one line per non-passing criterion. No rows → no line (existing output untouched).

### 7. `merge_ready` — untouched, by construction

- `crates/factory-verify` is **not modified**: `MergeReadiness`, `readiness()`, `ready()`, and the `present_ready` merge-ready comment stay byte-identical. No predicate input is added; a missing or failing record never satisfies or blocks anything in this slice. This is the "without weakening existing SHA-bound gates" guarantee — provable by the crate having zero diff.

### 8. Spec (`docs/specs/8A-verification-contracts.md` — protected)

- New subsection under §3, "Criterion evidence record": planner may bind deterministic commands to criteria (`criterion_checks` verdict field); bindings ride in the hash-bound body; the orchestrator executes each bound check in the repo's check sandbox against the pushed head after all deterministic gates; results recorded per (task, head, criterion), latest-wins, re-run on every drive; reviewers and `factory status` consume the record for the exact SHA; unbound checks dropped with warning; **`merge_ready` does not consume this record in this slice** — gating is a deferred human policy decision. One pointer line in §3 itself.

## Files to touch

| File | Change |
| --- | --- |
| `crates/factory-core/src/criterion.rs` (new) + `lib.rs` | `CriterionCheck`, `criterion_status`, module tests |
| `crates/factory-agent/src/lib.rs` | `PlannerVerdict.criterion_checks` + parse tests |
| `crates/factory-orchestrator/src/flow.rs` | `assemble_plan_md` param + section, `parse_criterion_checks`, `run_criterion_checks`, `criterion_evidence_block`, `planner_once`/`PlannerCycle::Plan`, `drive_implementation` wiring |
| `crates/factory-orchestrator/src/worker.rs` | `PlannerCycle::Plan` arm field (has `..`; mechanical) |
| `crates/factory-orchestrator/src/review.rs` | evidence param + rendering in `reviewer_prompt`, two call sites |
| `crates/factory-store/src/sqlite.rs` | DDL + `record_criterion_check`/`criterion_results` + tests |
| `crates/factory-cli/src/main.rs` | `print_gate` line + render test |
| `prompts/planner.md`, `prompts/implementer.md` | verdict field contract + implementer awareness line |
| `docs/specs/8A-verification-contracts.md` | §3 subsection + pointer |

## Test strategy (failing-then-green, AGENTS.md iron rule 5)

Write the tests first against the unimplemented API (red: compile failure), record the red `make test` run in the evidence field, implement, record green. `make test` = `cargo test --workspace` in `factory-runner-rust:local`; `make clippy`/`make fmt` clean.

New tests:
1. **factory-core::criterion** — `CriterionCheck` serde round-trip; `criterion_status` mapping (0/1/−1).
2. **factory-agent** — `parse_planner` with `criterion_checks` parses; absent field → `None` (backward compat, existing fixtures at lib.rs:963/976/984 keep passing); entry missing `command` → `RuntimeError::Parse`.
3. **factory-store** — fresh temp store opens with the table; record inserts; re-record same (task, head, criterion) overwrites (latest-wins); `criterion_results` filters by task+head; empty → `Vec::new()`.
4. **flow** — `assemble_plan_md` with checks: section present, hash differs from the no-checks body (commands ride in the approval), zero checks → byte-identical to pre-change body (existing tests at flow.rs:3006/3056/3845/3900 pass with `&[]`); `parse_criterion_checks` round-trip; `extend_plan_md`/`extend_plan_md_protected` keep the section and `parse_acceptance_criteria` still returns only the original criteria; binding-validation split (bound vs dropped: unbound text, empty command, multi-line command) as a pure function.
5. **review** — `criterion_evidence_block`: declared+recorded PASS renders command/status/exit/tail; declared+unrecorded renders the "no record" line; nothing declared → `""`; `reviewer_prompt` with `""` is byte-identical to the current prompt (backward-compat test).
6. **cli** — `print_gate` renders the criterion line with rows present (temp-store fixture following `tier1_merge_ready_and_tier2_reviewer_gate`, main.rs:1887) and nothing without.

Docker execution itself stays integration-level (no docker in unit tests — same line `run_checks` draws today); the pure split (binding validation, status mapping, rendering) carries the unit coverage.

## Assumptions (approval-gate surface)

1. **Evidence record, not predicate, in this slice.** The task allows either; the record is chosen because gating semantics for prose criteria are a human policy decision. Follow-up options (recorded here, not built): gate `ready()` on "every declared check passes" (vacuous when none declared), or on "every criterion has a bound check".
2. **Agent-authored commands, human-approved, sandbox-bounded.** Bound commands execute under the exact enforcement surface registry `checks` already have (no credential, registry-only egress, env allowlist, 30-min timeout, read-write worktree); the plan hash approval is the authorization. No new sandbox surface is introduced.
3. **No new event variant.** Results are observations (check_states precedent), not event-sourced facts; 12A recovery needs no change — a replayed drive re-runs checks idempotently.
4. **No `plan_versions` schema change.** Checks ride in the hash-bound body (the canonical carrier `parse_acceptance_criteria` already reads); the prose column stays as-is.
5. **No `config/repos.toml` change.** No new registry field, no per-repo opt-out: a repo whose planner declares no checks sees zero behavior change.
6. **`evidence.md` does not carry criterion results in this slice** — record docs are committed before the post-gate execution point, and SHA-binding beats doc-completeness. The durable record is the store + reviewer prompt + `factory status`. Follow-up if wanted.
7. **`crates/factory-verify` has zero diff** — the no-weakening guarantee.

## Out of scope (explicit)

- Gating `merge_ready`/`present_ready` on criterion results; fix-batch feeding of failing criterion checks; TUI display; evidence.md integration; an assertion DSL beyond commands (observable assertions are expressed as commands); updating the point-in-time gap report itself.

## Verification evidence plan

- Implementer evidence field carries: (a) red run — new tests committed against unimplemented API, `make test` output showing failure; (b) green run — `make test` after implementation; (c) `git diff --stat crates/factory-verify` empty; (d) the backward-compat assertions (byte-identical no-checks body/prompt) quoted.
- Reviewers get: the 8A §3 subsection, the zero-diff verify crate, and the failing-then-green pair.

## Scope

- `crates/factory-core/**`
- `crates/factory-agent/**`
- `crates/factory-orchestrator/**`
- `crates/factory-store/**`
- `crates/factory-cli/**`
- `prompts/planner.md`
- `prompts/implementer.md`
- `docs/specs/8A-verification-contracts.md`

## Protected paths declared

- `crates/factory-core/**`
- `crates/factory-agent/**`
- `crates/factory-orchestrator/**`
- `crates/factory-store/**`
- `docs/specs/8A-verification-contracts.md`

## Acceptance criteria

- Planner verdicts can carry `criterion_checks`; a verdict without the field parses exactly as today (backward-compat test in factory-agent; malformed entry fails parse_planner).
- assemble_plan_md renders declared checks in a `## Criterion checks` section inside the hash-bound body; a body with checks hashes differently from the identical body without; a body with zero checks is byte-identical to the pre-change assembly (existing assembly tests pass with an empty slice).
- drive_implementation executes each bound check in the repo's check sandbox against the pushed head after the drift/protected/secret gates and records pass/fail/error + exit code + output tail per (task, head, criterion); re-running the drive overwrites rows (idempotent under replay).
- Failing or unbound criterion checks change no state: no escalation, no push refusal, and crates/factory-verify has zero diff (MergeReadiness/readiness()/ready() byte-identical to pre-change).
- The reviewer prompt for a SHA with recorded results carries per-criterion evidence (command, status, exit code, tail); declared-but-unrecorded SHAs render an explicit no-record line; plans with no declared checks produce a prompt byte-identical to today.
- factory status (print_gate) prints the per-head criterion summary when rows exist and nothing when they do not.
- docs/specs/8A-verification-contracts.md documents the criterion-evidence record, including the explicit statement that merge_ready does not consume it in this slice.
- make test (cargo test --workspace, in-container) is green; the implementer's evidence shows the new tests failing (red) before implementation and passing (green) after; make clippy and make fmt are clean.

## Scope extension (approved drift)

- `pr-assets/criterion-evidence/criterion-evidence.svg`

