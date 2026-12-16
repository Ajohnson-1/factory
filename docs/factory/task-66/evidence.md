<!-- factory task 66 · plan-hash 8ccbd6281c8ac5c888b348ea0f8a0433f6aa9b7942030c0c1e15d78b64da627f -->

# Implementation evidence

## Evidence

python3 scripts/test_judge_openjev.py → 'Ran 10 tests ... OK' (exit 0, rerun after final edit). cargo test --workspace → CARGO_EXIT=0, 23 test-result-ok binaries, passed=588 failed=0 ignored=0; individually green: sqlite::tests::finish_run_records_wall_clock_duration, sqlite::tests::agent_runs_migration_keeps_old_rows_unknown, sqlite::tests::token_breakdown_separates_per_stage_usage, cmd_export_writes_one_parseable_line_per_task, budget::tests::each_cap_is_detected_independently. cargo fmt --all --check → exit 0. cargo clippy --workspace --all-targets -- -Dwarnings → exit 0 (after the type_complexity allow). Commit attempts: git hash-object -w → 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects'; commit namespace ×2 → 'git apply write blob: Could not create named temp file in .../objects'; sandbox facts: CapEff=0000000000000000, Seccomp:2, setpriv setresuid → Operation not permitted, objects/refs dirs 1000:996. git status shows exactly the 8 in-scope paths, nothing staged, no stray git temp files. Would-not-catch: unit tests pin query/digest semantics but not the live omlx judge endpoint (make judge is an operator step) nor a production-DB migration race (duplicate-column path tolerated by migrate_columns per the M3/M4 pattern); the duration ranges in tests are backdate-based (±1s tolerance), not clock-exact.

## Risk

Additive measurement only — no budget/dollar-cap behavior change (run_wall_clock_secs never enters first_exhausted; caps stay disabled per the 2026-12-09 directive). Worst cases: a bad ALTER on a live DB blocks Store::open (daemon boot) — mitigated by the idempotent duplicate-column-tolerant migration + a pre-change-shape migration test; the judge sees two extra digest keys (fixed rubric/questions untouched, so instrument wording is stable); TSV header grows two columns (reports are header-keyed). Reverted code reads a migrated DB fine: all pre-existing SELECTs name explicit columns and ignore the orphan duration_secs.

## How to revert

Revert the single factory(task-66) commit the drive creates on branch factory/task-66 (git revert <sha>), or reset the branch to f5869e2 before merge. No feature flag or config flip; the additive duration_secs column is harmless to the reverted code.

## Visual evidence

```mermaid
flowchart LR
    S["start_run\nstarted_at=now"] --> F["finish_run\n+ duration_secs =\nnow - started_at"]
    F --> R[("agent_runs\n+ duration_secs INTEGER\nvia RUN_ADDED_COLUMNS")]
    R -->|"runs_for / RunRow Serialize"| E["laya export runs[]\n(null for old/unfinished)"]
    R -->|"SUM"| U["usage().run_wall_clock_secs\ntoken_breakdown() per role"]
    E -->|"tokens_total / duration_secs_total"| J["judge digest + TSV report\n(unknown = empty cell)"]
```

