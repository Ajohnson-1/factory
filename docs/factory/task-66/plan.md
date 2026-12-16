<!-- factory task 66 · plan-hash 8ccbd6281c8ac5c888b348ea0f8a0433f6aa9b7942030c0c1e15d78b64da627f · tier Tier3 -->

# Add per-run wall-clock duration to store, usage queries, judge digest

## Plan

# G12 — per-run wall-clock duration: record, surface, judge

## Context

Gap G12 (`research/ai-evals-course-gap-report-2026-12-14.md:263`): the course's cost/latency bucket exists at half strength — tokens/tool_calls are recorded per run (`agent_runs`), but wall-clock duration is not, and the judge digest carries neither. `Usage.wall_clock_secs` (`crates/factory-store/src/sqlite.rs:893`) is task **age** (created→now), not per-run latency. Dollar caps stay disabled (2026-12-09 owner directive, 12A §10 / `factory-core/src/budget.rs:6-8`) — this is measurement only; nothing here re-enables a cap or feeds the new metric to `first_exhausted`.

Trilium checked: no prior G12 decision or handoff (search `factory cost latency duration G12` → 0 hits; `notes/factory` has no cost-bucket note). Conventions applied: the M3/M4 idempotent-migration pattern (`TASK_ADDED_COLUMNS`/`PLAN_ADDED_COLUMNS` + `migrate_columns`), the store's "unfinished runs contribute zero, never vanish" aggregate convention, `RunRow`'s verbatim `Serialize` into the laya export, AGENTS.md (tests are the contract; same-change doc update), and `scripts/test_check_pr_policy.py`'s stdlib-unittest style for the judge test.

```mermaid
flowchart LR
    S["start_run\nstarted_at=now"] --> F["finish_run\n+ duration_secs =\nnow - started_at"]
    F --> R[("agent_runs\n+ duration_secs INTEGER\nvia RUN_ADDED_COLUMNS")]
    R -->|"runs_for / RunRow Serialize"| E["laya export runs[]\n(null for old/unfinished)"]
    R -->|"SUM"| U["usage().run_wall_clock_secs\ntoken_breakdown() per role"]
    E -->|"tokens_total / duration_secs_total"| J["judge digest + TSV report\n(unknown = empty cell)"]
```

## Design

### 1. Store: record duration at finish (`crates/factory-store/src/sqlite.rs`)

- **DDL**: add `duration_secs INTEGER` to `DDL_AGENT_RUNS` as the **last** column (after `finished_at`). Last position is deliberate: `ALTER TABLE ADD COLUMN` appends at the end on migrated DBs, so fresh and migrated DBs agree for the positional SELECTs (`map_run_row` reads by index). The `tasks` table's DDL-vs-append position mismatch is the trap this avoids (`load_task` survives it only by selecting a column subset).
- **Migration**: `RUN_ADDED_COLUMNS: [(&str, &str); 1] = [("duration_secs", "ALTER TABLE agent_runs ADD COLUMN duration_secs INTEGER")]` + `migrate_agent_runs()` called from `Store::open` after `migrate_plan_versions` — the established idempotent pattern (duplicate-column race tolerated by `migrate_columns`).
- **`finish_run`**: signature **unchanged** (zero churn across the 11 call sites in `flow.rs`/`review.rs`). Rust-side computation matching `usage()`'s existing wall-clock pattern (no `julianday`/SQL-time precedent in the codebase): read `started_at`, `parse_ts`, `duration = (Utc::now() - started).num_seconds().max(0)`, write it in the same UPDATE as status/tokens/tool_calls/finished_at. A missing run or unparseable `started_at` degrades to NULL duration — accounting never fails a run (same philosophy as `extract_run_usage`'s "a run is never failed over accounting"). Semantics: row lifetime (dispatch→close) = factory-observed wall-clock including orchestration overhead; runs never finished keep NULL (unknown, never zero).
- **`RunRow`**: add `pub duration_secs: Option<i64>` (after `finished_at`, mirroring column order). `Serialize` carries it verbatim into the laya export `runs[]` — **zero CLI code change** for the export path. Update `map_run_row` and the column lists of `unfinished_runs`/`runs_for` (append `duration_secs` last, keeping index alignment).
- Unaffected readers (explicit-column SELECTs): `overhead_stats`, redaction queries, the redaction.rs test helper that raw-overwrites `finished_at`.

### 2. Surface duration in usage queries

- **`usage()`**: second aggregate `SELECT COALESCE(SUM(duration_secs), 0) FROM agent_runs WHERE task_id = ?1` → new **`Usage.run_wall_clock_secs: u64`** (`crates/factory-core/src/budget.rs`), documented as distinct from `wall_clock_secs` (task age). NULL→0 coalescing follows the existing tokens/tool_calls convention; the unknown-vs-zero distinction lives at the row/export level (`RunRow.duration_secs: Option`), which is exactly what the judge consumes. Metric-only: never consulted by `first_exhausted`.
- **`token_breakdown()`**: extend the per-stage view with per-role latency — returns `(role, tokens, tool_calls, duration_secs, run_count)`, `COALESCE(SUM(duration_secs), 0)` per role, doc comment updated. No production callers today (tests + a `pr-assets` SVG only).
- Compile-forced literal updates (no display changes): `Usage` at `budget.rs:156` (test) and `tabs.rs:673` (test); `RunRow` at `tabs.rs:604`, `tabs.rs:1010` (tests). TUI/CLI rendering untouched — the task scopes the query surfaces and the judge input.

### 3. Judge digest + report (`scripts/judge_openjev.py`)

- New `summarize_run_usage(runs)` → `(tokens_total, duration_secs_total)`: sum numeric `tokens` / `duration_secs` over `runs[]`; **a field no run carries stays `None`** (unknown ≠ 0 — old exports like `eval/laya-x.jsonl` have no `duration_secs` key; unfinished runs carry nulls; mixed coverage sums the known runs). Booleans rejected (`isinstance(t, bool)` guard).
- `build_digest`: add `"tokens_total"` / `"duration_secs_total"` keys; the digest serializes into the `/systemone` message, so no other plumbing. **`RUBRIC_INSTRUCTIONS` / `QUESTIONS` untouched** (fixed instrument; G1's label-leak fields `outcome_regressions`/`final_state` are a separate P0 task — not touched here).
- `TSV_COLUMNS`: insert `tokens_total`, `duration_secs_total` after `state` (reports are header-keyed; insertion is safe). Unknown renders as an empty cell — add a small None→"" formatter (`tsv_cell(None)` would print `"None"`). `--post-hoc` rank_score unchanged (metrics never rank).
- Module docstring: digest contents + the unknown semantics in one line.
- New **`scripts/test_judge_openjev.py`** (stdlib unittest, importlib-sibling load pattern of `test_check_pr_policy.py`): totals when fields present; `None` when no run carries a field (old shape, empty/missing `runs`); null tokens skipped; bools rejected; `TSV_COLUMNS` pins both new columns; None→"" formatter.

### 4. Export-path proof + docs

- Extend the existing CLI test `cmd_export_writes_one_parseable_line_per_task` (`crates/factory-cli/src/main.rs`, test-only — factory-cli is not protected): start+finish one run and start a second without finishing, then assert `lines[0]["runs"][0]["duration_secs"].is_number()` and `runs[1]["duration_secs"].is_null()` — proves the real export path carries the field through `laya_line`.
- `docs/specs/12A-orchestration-recovery.md` §2 "What `factory export laya` ships": one dated sentence — run rows now also carry `duration_secs` (wall-clock at finish; unknown for pre-2026-12-15 rows and unfinished runs). Export shape is a documented contract; AGENTS.md same-change rule.

## Files

- `crates/factory-store/src/sqlite.rs` — DDL, `RUN_ADDED_COLUMNS`, `migrate_agent_runs`, `Store::open`, `finish_run`, `RunRow`, `map_run_row`, `unfinished_runs`, `runs_for`, `usage`, `token_breakdown`, tests.
- `crates/factory-core/src/budget.rs` — `Usage.run_wall_clock_secs` + doc; test literal.
- `crates/factory-tui/src/tabs.rs` — test literals only.
- `crates/factory-cli/src/main.rs` — test extension only (export carries duration).
- `scripts/judge_openjev.py` — digest, TSV columns, docstring.
- `scripts/test_judge_openjev.py` — new.
- `docs/specs/12A-orchestration-recovery.md` — one dated sentence (§2).

## Test strategy

Rust (`crates/factory-store/src/sqlite.rs` tests):
1. `finish_run_records_wall_clock_duration`: backdate `started_at` 1 h via raw UPDATE (redaction.rs helper pattern), `finish_run`, assert `duration_secs` ∈ [3500, 3700] via `runs_for`; an immediate finish → `Some(≥0)`; a run never finished → `None`.
2. `agent_runs_migration_keeps_old_rows_unknown`: pre-create the DB file with the pre-change `agent_runs` DDL (inline old-shape const) + a raw `tasks` row + one old finished run; `Store::open` → old row reads `duration_secs: None`, `usage().run_wall_clock_secs == 0`; a new `start_run`+`finish_run` writes `Some`; reopening a second time succeeds (idempotent).
3. Extend `token_breakdown_separates_per_stage_usage` to the 5-tuple with backdated durations; NULL-usage run contributes 0 duration but still counts; `usage().run_wall_clock_secs` == sum over finished runs.

Python: `scripts/test_judge_openjev.py` per §3.

Verification (implementer):
- `make test` (containerized `cargo test --workspace`) plus `make fmt` / `make clippy` (registry checks: fmt+clippy+test; AGENTS.md forbids host cargo).
- `python3 scripts/test_judge_openjev.py` (stdlib only; CI runs python3 directly per recheck.yml's pattern).
- Live-endpoint judge run (`make judge`) is an operator step, not a gate — the omlx endpoint is environmental; digest behavior is pinned by the unit tests.

## Assumptions

1. **Duration = factory-observed wall-clock** (`agent_runs.started_at` → `finished_at`), recorded inside `finish_run` — the task says "record ... at finish time in factory-store"; it includes orchestration overhead and needs no runtime cooperation. (Alternative — omp stream timestamps — measures agent-internal time but needs stream/trace plumbing the task doesn't ask for.)
2. **Unknown = NULL at the row/export level**; aggregate queries coalesce to 0 per the existing store convention ("unfinished runs contribute zero, never vanish").
3. Digest/report carry **task-level totals**; per-role latency stays in the export `runs[]` / `token_breakdown()` (boring minimum; the course's per-component view is served by the breakdown).
4. TSV report columns are included because G12's minimal step says "digest/reports" even though the task text emphasizes the digest inputs; header-keyed reports make the insertion safe.
5. TUI/CLI displays unchanged; only compile-forced test literals touch those crates.
6. Old exports are not re-exported; the judge reports unknown for them honestly (no re-judging forced).
7. G1 (label fields in the digest) and G6 (instrument versioning) are separate tasks — this change adds data keys only, never rewords the fixed rubric.

## Protected paths

Registry entry `factory` (`config/repos.toml:127-150`) protects `scripts/**`, `crates/factory-store/**`, `crates/factory-core/**`, `crates/factory-tui/**`, `docs/specs/**` — all touched ⇒ tier3 full scrutiny. `crates/factory-cli` is not protected (test-only change).

## Scope

- `crates/factory-store/src/sqlite.rs`
- `crates/factory-core/src/budget.rs`
- `crates/factory-tui/src/tabs.rs`
- `crates/factory-cli/src/main.rs`
- `scripts/judge_openjev.py`
- `scripts/test_judge_openjev.py`
- `docs/specs/12A-orchestration-recovery.md`

## Protected paths declared

- `scripts/**`
- `crates/factory-store/**`
- `crates/factory-core/**`
- `crates/factory-tui/**`
- `docs/specs/**`

## Acceptance criteria

- After start_run + finish_run, agent_runs.duration_secs = finish−start whole seconds (test backdates started_at 1 h and asserts ≈3600); a run never finished keeps duration NULL.
- Store::open on a pre-change DB succeeds: old run rows read duration_secs None (unknown, not 0), a fresh finish_run writes Some(_), and a second open is idempotent.
- usage() returns run_wall_clock_secs = sum of the task's run durations (NULL→0), distinct from wall_clock_secs (task age); token_breakdown() returns (role, tokens, tool_calls, duration_secs, run_count).
- A finished run's duration_secs rides the laya export runs[] as a JSON number and an unfinished run's as null (asserted through cmd_export's real path).
- build_digest output carries tokens_total/duration_secs_total; a record whose runs carry neither field yields None for both (never 0); the TSV report has both columns with empty cells for unknown.
- make test (cargo test --workspace) plus fmt and clippy are green; python3 scripts/test_judge_openjev.py is green.
- docs/specs/12A-orchestration-recovery.md §2 notes duration_secs in run rows with a dated note.
- No budget/dollar-cap behavior changes: run_wall_clock_secs never enters first_exhausted; RUBRIC_INSTRUCTIONS/QUESTIONS and the digest's label fields (G1 scope) are untouched.

