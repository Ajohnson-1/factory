# Outcome-followup adjudication — task 69 (PR #79) × `e881808` (PR #87)

Adjudicated by task 77 (branch `factory/task-77`; PR number not yet assigned at write time), 2026-12-24.

**Adjudication: no regression in task 69's merged work.**

## Trigger

- Task 69 — owner-directed yolo plan auto-approval + SILENT Discord packets — merged as PR #79, merge commit `cdc96b8` (`cdc96b839fb0fbea2b53ac09c357894b21c0e789`, "Merge pull request #79 from Ajohnson-1/factory/task-69", 2026-12-22). Trilium note `ndRWeHORXWNE` (task-69 handoff): owner merge ("merge PR enable yolo and deploy"), yolo live post-merge.
- The outcome loop (12A §2 `OutcomeRegression`, built by task 65 / PR #66) observed `e881808c5716f8714fad74e61c79fa8fa68e9469` — "modulation: P1 profile registry, pin-check loader, shadow wiring, dark config knob (#87)", master 2026-12-24 — touching 4 of PR #79's 19 files, within `outcome_watch_days = 7` (`config/repos.toml:173`, factory entry).
- The four shared files (set intersection of `git diff --name-only cdc96b8^1 cdc96b8` and `git diff --name-only e881808^ e881808`, re-verified in this container): `config/repos.toml`, `crates/factory-cli/src/main.rs`, `crates/factory-core/src/repo.rs`, `crates/factory-orchestrator/src/flow.rs`.

## Mechanism — the flag is the specified file-overlap heuristic, not a detection

`detect_outcome_regression` (`crates/factory-github/src/lib.rs:816`) flags ANY post-merge commit inside the watch window that shares ≥1 file with the merged PR — pure path overlap, no semantic check; the newest such commit is reported as a "follow-up fix" (or "revert"). Specified behavior: `docs/specs/12A-orchestration-recovery.md:74` (`OutcomeRegression` row); loop design and the auto-create-follow-up behavior (gap 4/gap 11): `docs/factory/task-65/plan.md` (PR #66).

Systemic corroboration: the 2026-12-23 closeout (Trilium note `Vov4fAn9TqVA`) records "outcome loop: 14/19 merged tasks regressed". In an actively developed repo the heuristic flags most merged PRs; the flag rate is a property of the heuristic, not evidence of 14 regressions. Deciding whether a flagged observation is a real regression is exactly what this record does.

## Per-file disposition — `e881808` against task 69's work

`git show --numstat e881808 -- <intersection>` — every hunk is insertions-only, zero deletions:

| Shared file | `e881808` adds | Task 69's contribution to the same file | Interaction |
|---|---|---|---|
| `config/repos.toml` | +32/−0: two protected-path globs `crates/factory-modulation/**`, `modulation/**` (lines 163–164) + a commented-out `[repos.modulation]` example block (comment lines 240–268; `# [repos.modulation]` at line 247) | `[settings] yolo_mode = true` (line 22) | none — yolo flag untouched; the only uncommented "modulation" mentions in the file are the two globs; no `[repos.modulation]` table exists under any `[[repos]]` entry |
| `crates/factory-cli/src/main.rs` | +2/−0: `modulation: None` in two `RepoConfig` test fixtures (hunks at lines 3325, 3426) | CLI approval-skip + status yolo line; test `cmd_status_prints_yolo_line_when_enabled` (line 4254) | none — test fixtures only |
| `crates/factory-core/src/repo.rs` | +125/−0: `ModulationCfg` (line 301), `RepoConfig.modulation` field (line 193), 4 config tests (hunk from line 1458) | `Settings.yolo_mode` (line 518) + parse test `yolo_mode_defaults_off_parses_true_and_rejects_typos` (line 1249) | none — additive struct field; `Settings` untouched |
| `crates/factory-orchestrator/src/flow.rs` | +228/−0: `resolve_modulation()` (line 2595), one call site in `run_implementer_attempt` (line 2690), 2 tests (`resolve_modulation_records_the_shadow_resolution_and_injects_nothing` line 5196, `resolve_modulation_is_dark_when_disabled_or_unmatched` line 5254) | `yolo_approve()` (line 253) + test `yolo_approve_records_actor_yolo_and_noops_when_nothing_pending` (line 4364) | none — `yolo_approve` byte-identical to `cdc96b8`; `resolve_modulation` is dark (below) |

## Task 69's artifacts are untouched, and the modulation mechanism ships dark by construction

- `e881808` does not touch `worker.rs`, `crates/factory-store/src/settings.rs`, `crates/factory-store/src/sqlite.rs`, or the `crates/factory-discord/` crate — the SILENT-packet half of task 69 (verified: full file list of `e881808` contains none of them).
- `resolve_modulation` returns `Ok(None)` before any I/O when no `[repos.modulation]` table exists or it is not `enabled` (`flow.rs:2601-2606`) — and no such table ships in the registry — so no `ModulationResolved` event fires and the launch shape is byte-identical. Even when recorded, `ModulationResolved` is a state no-op: `apply` returns the task unchanged from any non-terminal state (`crates/factory-core/src/state.rs:188`), and P1 records `injected: false` (shadow-only; `crates/factory-core/src/event.rs:165`).
- The yolo path (`yolo_approve` → `store.approve_plan` with actor `yolo`; the worker walk reads `settings.yolo_mode` per tick) is byte-identical to `cdc96b8`.

## Test evidence

Re-run in the task-77 container at HEAD = `e881808` (branch `factory/task-77`), 2026-12-24, in the registry-check form used by the factory entry's `checks` (`config/repos.toml`):

    cargo test --workspace --all-targets

Result: exit 0. All 16 `test result:` lines are `ok`, aggregating to **956 passed / 0 failed** — the same 956/0 totals the planner observed. Verbatim line:

    test result: ok. 159 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.09s

The run includes all task-69 pinning tests — `flow::tests::yolo_approve_records_actor_yolo_and_noops_when_nothing_pending` (`flow.rs:4364`), `worker::tests::yolo_mode_auto_approves_parked_plan_rows` (`worker.rs:6406`), `repo::tests::yolo_mode_defaults_off_parses_true_and_rejects_typos` (`repo.rs:1249`), `tests::cmd_status_prints_yolo_line_when_enabled` (`main.rs:4254`) — plus `e881808`'s own modulation tests (factory-modulation crate tests, the 4 repo config tests, the state no-op test, the 2 flow shadow tests).

Prior evidence (for the record, not re-verified here): the planner container ran `cargo test --offline --workspace` at `e881808` on 2026-12-24 — 956 passed / 0 failed, exit 0 (15 test binaries + doctests).

## Adjudication

Adjudication: no regression in task 69's merged work.

The observation stands only as a file-overlap fact — `e881808c5716f8714fad74e61c79fa8fa68e9469` did touch 4 of PR #79's 19 files after the merge; that fact is true and needs no correction. It does not indicate a behavior change: all four shared files changed insertions-only, task 69's code paths are byte-identical, the modulation mechanism ships dark by construction, and the workspace suite is green. The "land a fix" branch does not apply; the "document" branch does. No code, config, CI, or workflow changes ship with this record; `e881808` stands as merged.

## Addendum — second flag `808b5ab` (PR #89, modulation P2): same adjudication

The outcome loop raised a second `OutcomeRegression` on task 69 on 2026-12-24: `808b5ab8dd9376bb3782a124bfdd659851da70fd` — "modulation: P2 evidence-gated verdicts — trace-verified checks, reviewer gates, plan matrix (#89)", master 2026-12-24 — touching 4 of PR #79's files (`config/repos.toml`, `crates/factory-core/src/repo.rs`, `crates/factory-orchestrator/src/flow.rs`, `crates/factory-orchestrator/src/worker.rs`). It wrote escalation id=195 and **no follow-up task**: the one-follow-up-per-source guard (`tasks_origin_task_id_uq`, `crates/factory-store/src/sqlite.rs`) found task 69 already carries task 77, so the observation is recorded but not re-tasked.

**Adjudication: no regression — identical to `e881808`.** The P2 merge is additive modulation feature work (the §3 evidence gates), it ships dark (no active `[repos.modulation]` table — the registry block stays commented), and it touches none of task 69's logic:

- The P2 diff adds/removes **zero** lines referencing task 69's `yolo`/`SILENT`/`diagram`/`packet_subject` tokens in the four overlap files; its 23 deletions across them are all P2's own modulation edits (the P1 shadow-doc rewording, the `assemble_plan_md` matrix signature, the `Box<verdict>` variant change).
- `crates/factory-discord/` (task 69's SILENT-packet half) and `crates/factory-store/` (yolo settings persistence) are **not touched by P2 at all** — the same two crates the P1 adjudication found untouched.
- Task 69's artifacts are intact on master: `yolo_mode = true` (`config/repos.toml:22`), the `diagram.rs`/SILENT embeds, the `yolo_approve` path.
- Workspace suite green at master post-P2: **991 passed / 0 failed**, clippy `-Dwarnings` clean, `cargo fmt --all` applied.

The observation stands only as a file-overlap fact; it indicates no behavior change. `808b5ab` stands as merged. This addendum was recorded by the owner's assistant session after the P2 merge (the guard blocked a second follow-up task, so it rides as a record rather than a task); the heuristic-tightening observation below applies unchanged to both flags.

## Owner observation (deliberately out of scope)

Tightening the heuristic (minimum overlap count, revert-only reporting, or a semantic filter) would be a 12A §2 spec change (`docs/specs/**` is protected — its own task + owner decision). Noted as an observation; not actioned here.

## Citations

- Task 69 — yolo plan auto-approval + SILENT Discord packets; Trilium note `ndRWeHORXWNE` (task-69 handoff, `notes/factory/`).
- PR #79; merge `cdc96b8` (`cdc96b839fb0fbea2b53ac09c357894b21c0e789`, 2026-12-22).
- `e881808c5716f8714fad74e61c79fa8fa68e9469` — PR #87 (modulation P1: profile registry, pin-check loader, shadow wiring, dark config knob), master 2026-12-24.
- Task 65 / PR #66 — outcome-loop actuator (observation → auto-created follow-up task); `docs/factory/task-65/plan.md`.
- `docs/specs/12A-orchestration-recovery.md` §2 — `OutcomeRegression` (line 74): the specified overlap heuristic, `outcome_watch_days` window, loop-closing gap 4.
- Trilium note `Vov4fAn9TqVA` — factory task closeouts 2026-12-23: the 14/19 outcome-loop rate; task 69's row closed at `cdc96b8`.
- `crates/factory-github/src/lib.rs:816` — `detect_outcome_regression` (the detector).
- `config/repos.toml` factory entry — `outcome_watch_days = 7` (line 173); `protected_paths` (this record lives under `docs/factory/**`, which is not protected — the entry protects `docs/specs/**` only).