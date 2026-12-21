<!-- factory task 58 · plan-hash 61c123047f2b0203feee905599009ededfaeefeda90ffa9a300a0025176f6f35 · tier Tier3 -->

# Separate outcome from process: trajectory + trace-validity checks

## Plan

# G8 — Process-vs-outcome evaluation: event-log trajectory checks + agent trace audit

## Context

Gap G8 (`research/ai-evals-course-gap-report-2026-12-14.md`, M4 section): the one judge that scores traces (`scripts/judge_openjev.py`) conflates outcome and process — `build_digest` sends final-state counts and asks for one quality score, so a "right answer, broken path" run scores well; there are no trajectory checks (required step present? in order? step output consumed?) and no tool-call validity audit — the omp tool stream is counted (`extract_run_usage` counts `tool_execution_start`), never audited.

What already exists to build on (all verified in-repo):

- **Event log**: `TaskEvent` vocabulary (`crates/factory-core/src/event.rs`), append-only with `seq`/`dedup_key`; `factory export laya` (`cmd_export`/`laya_line`, factory-cli) ships per task: `events[]` (Recorded envelopes), `runs[]` (`run_id`, `role`, `status`, `trace_path`, `tokens`, `tool_calls`), `state`, `plan_versions`, `findings`, `verdicts`, `outcome_regressions`.
- **Traces**: `write_trace` (factory-agent) writes `<container>.trace.txt` = optional `# omp session <id>` header + omp JSONL stdout + `--- stderr ---` + stderr, redacted before write (11A §6). Exports carry `trace_path` references only (12A §2) — bodies live on the deploy host.
- **omp stream schema** (verified against the shipped binary): `tool_execution_start {type, toolCallId, toolName, args, intent?}`, `tool_execution_end {type, toolCallId, toolName, result, isError}`, `tool_execution_update {…args, partialResult}`. Tool names, arguments, results, and error flags are all in the stream — every check below is mechanically decidable.
- **State-machine facts the rules must respect** (read from `state.rs`/`flow.rs`/corpus, NOT changed): `BudgetExhausted` and non-retryable `AgentRunFailed` reach `Escalated` **without** an `Escalated` event (legacy task 8); planner runs historically escaped `agent_runs` (flow.rs:2544 comment; no legacy record has a planner run row); `merged.sha` is the merge commit, NOT the PR head (squash merges — legacy tasks 1/3/7); pr-agent is a non-omp runtime (pr_agent.rs) whose rows carry `trace_path: null` even when `completed` (legacy tasks 4/5/7); every legacy record carries a duplicated `task_created` (migration artifact, two dedup schemes).

**Rule set validated live against the corpus during planning**: the checks below were executed over all 10 records of `eval/laya-x.jsonl` and produce **zero false FAILs**. Three candidate checks were dropped/adjusted on that evidence: `merged.sha == last PR head` (wrong — squash merges), "planner run row must exist" (wrong — legacy escape), "completed run ⇒ trace_path" for pr-agent (wrong — no trace artifact). The implementer re-runs this as the regression pin (Verification §2).

No trace-audit code exists anywhere in the repo (searched `scripts/`, `crates/`); "extend the agent trace audit" is read as "build the audit the gap report says is missing" (M4: "the omp tool stream is counted (`tool_calls`), not audited").

## Decisions

1. **Ship in `scripts/`, not `factory-verify`.** factory-verify is the in-pipeline Rust PR gate (`merge_ready`, frozen SHA); these are post-hoc evaluators over an export, matching the Python eval family (`run_eval.py`, `judge_openjev.py`, `check_pr_policy.py`). This also honors "do not change the state machine" structurally: no crate, store, or CLI change at all. `scripts/**` is a protected path in the factory registry (`config/repos.toml`) ⇒ Tier 3 delta declaring exactly `scripts/check_process.py` + `scripts/test_check_process.py`.
2. **One script, two check families, three modes** — `trajectory` (event log only), `traces` (needs `--traces-dir`), `all` (default). Separate modes because the inputs differ (traces are optional bodies); one entry point because both answer the same question the gap poses: *is the process well-formed, independent of the outcome?*
3. **Separation is structural.** The script never reads `outcome_regressions` (grep-visible, pinned by a test); the exported `state` is used ONLY to select which presence rules apply (a Merged record owes the full chain; an in-flight record owes none) — never to compute a verdict. Outcome stays the judge/store axis; `judge_openjev.py` and its TSV columns are untouched (its instructions are a fixed instrument — "never reword casually").
4. **Versioned instrument constants** (`KIND_EXPECT`/`BANDS` precedent in run_eval.py): `PROCESS_RULES_VERSION`, `KNOWN_TOOLS`, `ARG_SHAPES`, `FORBIDDEN_BY_ROLE` are module constants with "extend deliberately" comments; the rules version rides every report line/TSV row (pre-empts G6's unpinned-score trap).
5. **Unknown ⇒ loud, never silent.** Unknown event types are inert (forward-compatible vocabulary); unknown tool names FAIL with the remedy printed (extend `KNOWN_TOOLS` deliberately, or `--allow-tool`); an MCP-shaped name (`^mcp__<server>__<tool>$`, e.g. the Trilium MCP tools the prompts mandate) is never "invented". Runtime-rejected calls give a name-independent second evidence path.
6. **pr-agent runs are excluded from trace audit** (non-omp stream — auditing pr-agent CLI output as an omp stream would produce a misleading "0 calls PASS"); they SKIP with an explicit N/A note.

## Design

### CLI

```
python3 scripts/check_process.py <mode> <dataset.jsonl> \
    [--traces-dir DIR] [--allow-tool NAME]... [--report PATH]
mode ∈ trajectory | traces | all   (default: all)
```

- Dataset parsing reuses `judge_openjev.read_records` + `event_payload` (Recorded-envelope unwrap; the M5-review bug class where reading `type` off the envelope silently yielded 0). Cross-script import is the established pattern (`run_eval.py` imports `judge_openjev`). stdlib only.
- Trace resolution: `--traces-dir DIR` maps `basename(trace_path)` → `DIR/<name>` (container names embed the task id — unique). No dir / missing file / `trace_path: null` ⇒ SKIP with a note citing the export-ships-paths-only contract (12A §2).
- Exit codes (run_eval/judge discipline): **0** all PASS/SKIP · **1** any FAIL · **2** dataset unreadable (infra outranks verdict).
- Output: one line per record (trajectory) and per run (traces) + per-family summary; `--report PATH` additionally writes a TSV (`unit, task_id, repo, tier, state, mode, verdict, failed, flags, checks_run, checks_skipped, rules_version`). Default is stdout-only (diagnostic scan, run_eval.py precedent); the judge's report-file behavior is deliberately not copied.

### Trajectory checks (event log; T-numbers are the report's check names)

Integrity:
- **T1 genesis_present** — ≥1 `task_created`.
- **T2 genesis_first** — first event (seq order) is `task_created`; **duplicates tolerated** (legacy migration artifact — present in all 10 corpus records; flagging it would fail the known-good corpus).
- **T3 seq_monotonic** — `seq` strictly increasing (append-only discipline, 12A §1).

Order (first-occurrence positions; rule applies when both event types occur):
- **T4** plan_generated → **T5** plan_approved → **T6** implementation_started → **T7** pr_created → **T8** pr_updated / **T9** ci_started / **T10** ci_completed / **T11** review_started; **T12** review_started → findings_consolidated; **T13** ci_started → ci_completed; **T14** pr_created → merged.

Presence (selected by `state`; non-terminal states SKIP presence with an "in-flight/stale export" note):
- **T15** `Merged` ⇒ chain {task_created, plan_generated, plan_approved, implementation_started, pr_created, ci_completed, merged} all present.
- **T16** `Cancelled` ⇒ task_created + cancel_requested.
- **T17** `Rejected` ⇒ task_created + (plan_rejected | escalation_abandon).
- **T18** `Escalated` ⇒ task_created + (escalated | budget_exhausted | agent_run_failed) — the disjunction is required: budget/failure paths park `Escalated` without an `Escalated` event (corpus task 8).

Consumption (later steps consume earlier outputs):
- **T19** `plan_approved.plan_version_id` ∈ earlier `plan_generated.plan_version_id`s.
- **T20** `implementation_started.run_id`: present in `runs[]` ⇒ `role == "implementer"` (mismatch FAILs); absent ⇒ FAIL `orphan_run`.
- **T21** `planning_started.run_id`: present ⇒ `role == "planner"`; absent ⇒ **soft flag** `planner_run_unrecorded` (legacy escape, flow.rs:2544 — not a defect).
- **T22** `ci_completed.head_sha` ∈ earlier `pr_created`/`pr_updated` `head_sha`s (empty prior set ⇒ FAIL — CI ran on a head no PR carried).
- **T23** `findings_consolidated.head_sha` ∈ earlier `review_started` `head_sha`s (empty ⇒ FAIL).
- **T24** `status == "completed"` runs of omp roles carry `trace_path` (trace is a mandated artifact — `write_trace` failure fails the run); **pr-agent exempt** (no trace artifact; corpus tasks 4/5/7).

Explicit non-checks (evidence-driven): `merged.sha` vs PR head equality (squash merges produce a new sha — corpus tasks 1/3/7); planner-run-row existence (legacy escape); bash command semantics and `task`-subagent policy (no static ground truth — the read-only mount and egress firewall are the mechanical guards, 11A).

Per-record verdict: FAIL if any check FAILs, else PASS (skip counts printed; presence skips on non-terminal records are noted, not failures).

### Trace audit checks (per run; omp roles only)

Parse: skip `# `-prefixed header line; JSONL until the exact `--- stderr ---` separator (stderr ignored); unparseable stream lines are soft-flagged, never fatal (redaction substitutes `[redacted:name]` — JSON stays valid, but the parser does not assume it). Calls pair by `toolCallId` (start = name+args; end = isError+result; `tool_execution_update` ignored for checks).

- **A1 invented_tool** — `toolName` ∉ `KNOWN_TOOLS` and not matching `^mcp__[A-Za-z0-9_-]+__[A-Za-z0-9_-]+$` ⇒ **FAIL**; flag line prints the remedy (extend `KNOWN_TOOLS` deliberately, or `--allow-tool <name>`, which demotes that name to a soft flag). Seed list (~33 names) verified against the shipped binary's tool registrations + `omp://` tool docs + the harness tool inventory; implementer re-verifies against the runner image's omp version.
- **A2 wrong_args** — required-key/type table for mode-stable tools only: `read{path:str}`, `write{path:str,content:str}`, `bash{command:str}`, `edit{input:str}` (hashline default mode — documented mode dependency), `grep{pattern:str}`, `glob{pattern:str}`, `web_search{query:str}`. Missing key or wrong primitive type ⇒ **FAIL**. Tools outside the table get name-only checks (no schema guesswork).
- **A3 forbidden_call** — mutating set {`write`, `edit`, `ast_edit`} from roles with read-only worktrees: planner, correctness, security, maintainability (grounded: `worktree_readonly: true` at flow.rs:811 / review.rs:1575; implementer exempt — writing is its job). `bash` is NOT forbidden (read-only mount is the mechanical guard). Unknown role ⇒ no policy + soft note (KIND_EXPECT discipline).
- **A4 runtime_rejected_tool** — end event `isError` AND serialized result matching `/unknown tool|no such tool|not registered|unrecognized tool/i` ⇒ **FAIL** (name-independent runtime evidence; loose matcher degrades to no-fire, never false-fires).
- **A5 tool_error** — other `isError` ends ⇒ **soft flag** (missing file, bash exit, edit rejection are normal agent experience).
- **A6 dangling_call** — start without end ⇒ soft flag (timeout-killed runs legitimately truncate).
- **A7 end_without_start**, **A8 unparseable_stream_line** ⇒ soft flags (malformed/corrupt stream).

Per-run verdict: FAIL if any FAIL-severity flag, else PASS; SKIP when the body is unavailable, `trace_path` null, or role is pr-agent (N/A note). `--allow-tool` is repeatable.

```mermaid
flowchart LR
  E["factory export laya<br/>events[] · runs[] · state"] --> C["scripts/check_process.py"]
  T[("trace corpus<br/>--traces-dir (optional)")] --> C
  C -->|"T1-T24 event-log rules"| P["per-record process verdict<br/>PASS / FAIL / presence-SKIP"]
  C -->|"A1-A8 trace rules"| R["per-run verdict<br/>PASS / FAIL / SKIP(N/A)"]
  P --> O["stdout + exit 0/1/2<br/>optional --report TSV (rules_version pinned)"]
  R --> O
  J["judge_openjev.py — outcome axis"] -. "untouched" .-> J2[("eval/judge-report-*.tsv")]
```

## Files to touch

- **NEW `scripts/check_process.py`** — the two check families, CLI, output, exit codes. Module docstring carries the usage + data contract (judge_openjev.py precedent — it is the usage doc). Imports `read_records`/`event_payload` from `judge_openjev`.
- **NEW `scripts/test_check_process.py`** — stdlib unittest (NO pytest; `test_check_pr_policy.py` precedent), loading the script via `importlib.util.spec_from_file_location` with the scripts dir on `sys.path` (so the `judge_openjev` import resolves); synthetic export records + synthetic trace files in `tempfile` dirs (write_trace format pinned by its factory-agent tests — no real trace bodies exist off-host).

No other file changes: no crates, no store/CLI, no judge, no Makefile, no CI, no compose, no docs (script docstring is the doc; a README row / weekly-scan wiring are operator decisions noted as non-goals).

## Test strategy (test_check_process.py)

Trajectory (synthetic export lines, each a failing-then-green pin):
1. clean merged record (full chain, consistent ids/roles/shas) → PASS, exit 0 via `main()`.
2. merged record missing `pr_created` → FAIL T15; 3. `ci_completed` before `pr_created` → FAIL order; 4. `plan_approved` consuming an ungenerated `plan_version_id` → FAIL T19; 5. `ci_completed` with unknown `head_sha` → FAIL T22; 6. `implementation_started` orphan run_id → FAIL T20; wrong-role run row → FAIL T20; 7. non-monotonic `seq` → FAIL T3; 8. duplicate `task_created` → NO fail (genesis semantics); 9. cancelled/rejected/escalated presence rules incl. `budget_exhausted`-parked escalation; 10. non-terminal record → presence SKIP, order/consumption still run.

Trace audit (synthetic trace files):
11. clean omp trace (read/bash, correct args) → PASS; 12. invented tool (`str_replace_editor`) → FAIL A1; 13. `read` without `path` → FAIL A2; 14. `bash` with numeric `command` → FAIL A2; 15. planner-role trace calling `edit` → FAIL A3; same call under implementer role → no A3; 16. `mcp__trilium_search_notes` → not invented; 17. `--allow-tool str_replace_editor` demotes the A1 FAIL; 18. missing trace body / no `--traces-dir` → SKIP with note; 19. `isError` end → soft A5, not FAIL; 20. truncated trace (start w/o end) → soft A6; 21. trace with `--- stderr ---` + non-JSON stderr → parses, zero flags; 22. `[redacted:NAME]` inside args → parses, no invented-tool flag; 23. pr-agent role run → SKIP N/A; 24. runtime-rejected end (isError + "unknown tool" text) → FAIL A4 even for a known name.

## Verification evidence plan (implementer runs, in order)

1. `python3 scripts/test_check_process.py` → green (stdlib unittest, no network).
2. **Corpus pin**: `python3 scripts/check_process.py trajectory eval/laya-x.jsonl` → exit 0, all 10 records PASS (rule set validated during planning — 0 false FAILs; this is the regression gate the rules must not break).
3. `python3 scripts/check_process.py traces eval/laya-x.jsonl` (no `--traces-dir`) → exit 0, every run SKIP with the 12A §2 note (honest degradation over the real corpus).
4. `python3 scripts/check_process.py all eval/laya-x.jsonl --report /tmp/proc.tsv` → TSV rows carry `rules_version`; exit codes 0/1/2 exercised by the unit tests' `main()` calls.
5. Review grep: no `outcome_regressions` read in `check_process.py`; `git diff --stat` confined to the two new `scripts/` files.
6. No Rust surface changes ⇒ cargo gates not exercised by this diff (state machine, store, judge untouched by construction).

## Assumptions (for the approval gate)

1. "Extend the agent trace audit" = build the audit from zero — no trace-audit code exists (gap report M4 evidence confirmed by search).
2. Invented-tool FAILs on name alone (A1), with deliberate-extension discipline + `--allow-tool` + MCP pattern + name-independent A4 confirmation — a stale registry is fixed once, deliberately; a check that never fails is not a check.
3. `state` selects presence rules only; verdicts never condition on merge/regression outcome; `outcome_regressions` is never read.
4. `edit` arg table pins the hashline wire contract (omp default; runner image ships default config) — documented mode dependency.
5. pr-agent runs are audit N/A (non-omp runtime), excluded from A-checks and T24.
6. Operator-run script (like `make judge`); NOT wired into CI (`recheck.yml`) or the weekly scan (`factory-eval`) in this change — both are protected surfaces and scheduling is an operator decision (follow-up, not deferred work: the script is the deliverable the task names).
7. `KNOWN_TOOLS`/`ARG_SHAPES` seeds pinned to the current omp binary (verified via binary string extraction + `omp://` docs during planning); implementer re-verifies against the runner image's omp version at implementation time.

## Trilium context applied

- `notes/factory/m5-plan-2026-12-02.md` (P4 + conventions): eval reports land under `eval/` when written; scoring is informational, never gating (S3*); every behavior change is a failing-then-green test; protected-touching PRs carry a Tier 3 delta declaring exactly their paths — this plan declares `scripts/**`.
- `notes/README.md`: session artifacts belong in Trilium, not the repo — this plan leaves no stray files under `/work`.
- `research/ai-evals-course-gap-report-2026-12-14.md` G8 + M4: the check taxonomy (required steps present / in order / outputs consumed; invented tools / right-tool-wrong-args / prohibited calls) is taken verbatim as the requirement source.

## Non-goals

- No state-machine/store/CLI change; no judge change; no scheduling (CI/weekly) wiring; no trace-body embedding in exports (privacy/size contract, 12A §2); no bash-command or subagent-policy semantics; no README/docs edits (follow-up if the operator adopts the script into the weekly loop).

## Scope

- `scripts/check_process.py`
- `scripts/test_check_process.py`

## Protected paths declared

- `scripts/**`

## Acceptance criteria

- `python3 scripts/test_check_process.py` exits 0 (stdlib unittest only, no pytest, no network).
- `python3 scripts/check_process.py trajectory eval/laya-x.jsonl` exits 0 with a per-record PASS line for all 10 legacy records — zero false FAILs on the known-good corpus (rule set validated during planning).
- `python3 scripts/check_process.py traces eval/laya-x.jsonl` without --traces-dir exits 0 with every run SKIP and a note citing the export-ships-paths-only contract (12A §2).
- Unit tests prove each FAIL class fires on synthetic fixtures: merged record missing a chain step; out-of-order events; plan_approved consuming an ungenerated plan_version_id; ci_completed with an unknown head_sha; orphan/wrong-role implementer run_id; non-monotonic seq; invented tool name; missing/wrong-typed required arg; planner-role edit call (forbidden); runtime-rejected tool.
- `--allow-tool <name>` demotes that name's invented-tool FAIL; MCP-shaped names (mcp__trilium_*) are never flagged as invented; duplicate task_created and budget_exhausted-parked escalation do NOT fail.
- Trace bodies resolve via --traces-dir basename matching: clean omp trace PASSes; truncated trace raises a soft dangling flag; non-omp pr-agent runs SKIP as N/A; --- stderr --- sections and [redacted:*] content parse without false flags.
- Exit codes: 0 clean, 1 any FAIL, 2 dataset unreadable; report lines label the process verdict independently of state, and check_process.py never reads outcome_regressions (grep-visible, test-pinned).
- Diff is confined to scripts/check_process.py and scripts/test_check_process.py — no changes under crates/, scripts/judge_openjev.py, Makefile, config/, docs/specs/, .github/; PR carries the Tier 3 delta declaring scripts/**.

