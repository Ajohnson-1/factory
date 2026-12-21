<!-- factory task 51 · plan-hash 61420e39c45de4ba70baa8af5aef73776127f6f32e8614ba9005b10a0089a959 -->

# Implementation evidence

## Evidence

docker absent in this environment => the Makefile's exact cargo commands ran directly (cargo/rustc 1.100.0, git 2.39.5 present so git-dependent tests executed for real). IMPORTANT: first workspace test run was stale-cache (shared /tmp/omp-target built 16:4x from another branch base; source mtimes 2026-12-16 older than artifacts => cargo freshness skipped recompiles; the cached orchestrator binary had 102 tests, missing the 4 new ones). Invalidated all 46 workspace .rs sources via touch (Cargo.lock byte-identical between master and HEAD, so third-party dependency cache remained valid) and re-ran: (1) cargo fmt --all -- --check => exit 0, 'FMT-CHECK-OK'. (2) cargo clippy --workspace --all-targets -- -Dwarnings => 'Checking' lines for all 12 workspace crates (core, exec, github, git, deploy, store, verify, agent, discord, tui, orchestrator, cli), zero warnings/errors, exit 0. (3) cargo test --workspace --all-targets => exit 0, 'test result: ok' on all 12 binaries, aggregate 588 passed / 0 failed; log shows 'Compiling factory-store/factory-orchestrator/factory-cli ...' confirming current-source rebuild. Named tests observed passing by name: worker::tests::outcome_regression_creates_one_prioritized_followup, outcome_followup_survives_restart_without_duplication, outcome_second_distinct_sha_appends_event_no_second_task, tick_walk_claims_the_followup_before_the_backlog, claim_cap_finishes_in_flight_rows_before_starting_new_ones (pin, unmodified), sqlite::tests::followup_task_is_one_per_source_at_priority_one, open_tasks_orders_followups_before_the_backlog, open_migrates_the_m2_task_shape. Acceptance criteria 2-7 map to these tests (one-follow-up + FOLLOWUP-CREATED + event/packet unchanged; restart redelivery + distinct-dedup-key no-second-task; second distinct sha appends event but no task; outcome_watch_days=0 asserts zero followup rows; claim order + pin; migration backfill priority 0/origin NULL/index present/None on existing origin; CLI status test asserts the new aggregate wording). Would NOT catch: live GitHub outcome probing (ScriptedProbe only), real container launches for the created task (pre-existing drive path), TUI/Discord rendering of the status line beyond unit assertions, and the migration test uses a synthesized pre-change DB shape rather than a real production DB file.

## Risk

Worst case if shipped: a false-positive detector observation spawns a priority-1 Received task that claims claim-cap credit ahead of the backlog and whose prompt misleads the planner; the origin UNIQUE guard caps it at one per source, the human plan-approval gate plus NOTIFY_PLAN ping stand in front of any implementation, and in-flight tasks are never interrupted — so the blast radius is backlog noise and one wasted human plan review per bad observation, never unattended code change. Schema risk is bounded: two additive columns with defaults plus a partial index, migration-tested on the old shape.

## How to revert

git revert 762078c (single commit on factory/task-51). Operational opt-out without code revert: set outcome_watch_days = 0 for every repo in config/repos.toml — the watch stops, so no new follow-ups are created (existing follow-up rows remain ordinary Received tasks a human can cancel).

## Visual evidence

```mermaid
flowchart TD
  M["Merged task S"] -->|"daily within outcome_watch_days"| P["OutcomeProbe.observe"]
  P -->|"Some sha + summary"| E["append OutcomeRegression event — UNCHANGED<br/>dedup outcome:S:sha + escalation packet"]
  P -->|"Some sha + summary, EVERY observation"| F["NEW create_followup_task S->F<br/>Received · priority 1 · origin_task_id = S<br/>partial UNIQUE: at most one per source"]
  F -->|"FOLLOWUP-CREATED log line"| W["tick walk: ORDER BY priority DESC, id"]
  W --> PL["daemon planner cycle"]
  PL --> AP["AwaitingPlanApproval — human gate + NOTIFY_PLAN"]
  AP -->|"approve"| IM["Implement -> PR -> merge"]
  F -.->|"F's own merge re-observed on S — blocked by origin guard"| P
```

