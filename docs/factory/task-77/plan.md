<!-- factory task 77 · plan-hash 8e062ecd400c6b348b1d9d3eadcefb2ebc46890e082c52ef8c3ec9e4b72a8bcc · tier Tier1 -->

# Adjudicate task-69 outcome follow-up: e881808 overlap, no regression

## Plan

# Adjudication of the task-69 outcome flag — e881808 overlap is additive, not a regression

**TL;DR.** The outcome loop flagged task 69 (PR #79) because commit `e881808c5716f8714fad74e61c79fa8fa68e9469` (PR #87, modulation P1) touched 4 of PR #79's 19 files inside the 7-day watch window. Investigation: the flag is a file-overlap heuristic firing on an orthogonal, insertions-only commit. Task 69's yolo-mode + SILENT-packet work is byte-intact at `e881808`, the modulation mechanism ships dark by construction, and the full workspace suite is green (956 passed / 0 failed). **No regression; no code fix lands.** Deliverable: one docs-only record.

## Trigger

Auto-created follow-up from the outcome loop (12A §2 `OutcomeRegression`; built by task 65 / PR #66). For task 69 (PR #79, merged `cdc96b8` 2026-12-22), the watcher observed `e881808c5716f8714fad74e61c79fa8fa68e9469` — 'modulation: P1 profile registry, pin-check loader, shadow wiring, dark config knob (#87)', on master 2026-12-24 — touching 4 of the 19 files PR #79 changed, within `outcome_watch_days = 7`. The four files (verified by set intersection of the two diffs): `config/repos.toml`, `crates/factory-cli/src/main.rs`, `crates/factory-core/src/repo.rs`, `crates/factory-orchestrator/src/flow.rs`.

## Investigation

### 1. The flag fired as designed — it is a heuristic, not a detection

`detect_outcome_regression` (`crates/factory-github/src/lib.rs:816`) flags ANY post-merge commit within the window that shares ≥1 file with the merged PR — pure path overlap, no semantic check; the newest such commit is reported as a 'follow-up fix' (or 'revert'). Specified behavior: `docs/specs/12A-orchestration-recovery.md:74`; designed in `docs/factory/task-65/plan.md` (gap 4/11): every observation auto-creates one prioritized follow-up task, and deciding whether it is a real regression is this task's job.

Systemic corroboration: the 2026-12-23 closeout handoff (Trilium `notes/factory/`, note `Vov4fAn9TqVA`) records 'outcome loop: 14/19 merged tasks regressed' — in an actively developed repo the heuristic flags most merged PRs. The flag rate is a property of the heuristic, not evidence of 14 regressions.

### 2. What e881808 actually did to the four shared files

`git diff --numstat e881808^ e881808` over the intersection — all insertions, zero deletions:

| Shared file | `e881808` adds | Task 69's contribution to the same file | Interaction |
|---|---|---|---|
| `config/repos.toml` | +32/-0: two protected-path globs (`crates/factory-modulation/**`, `modulation/**`, lines 163-164) + a commented-out `[repos.modulation]` example block | `[settings] yolo_mode = true` (line 22) | none — yolo flag untouched |
| `crates/factory-cli/src/main.rs` | +2/-0: `modulation: None` in two `RepoConfig` test fixtures | CLI approval-skip + status yolo line (test `cmd_status_prints_yolo_line_when_enabled`, line 4254) | none — fixtures only |
| `crates/factory-core/src/repo.rs` | +125/-0: `ModulationCfg` (line 301), `RepoConfig.modulation` field (line 193), 4 config tests | `Settings.yolo_mode` (line 518) + parse test `yolo_mode_defaults_off_parses_true_and_rejects_typos` (line 1249) | none — additive struct field |
| `crates/factory-orchestrator/src/flow.rs` | +228/-0: `resolve_modulation()` (line 2595), one call site in `run_implementer_attempt` (line 2690), 2 tests | `yolo_approve()` (line 253) + test (line 4364) | none — `yolo_approve` byte-identical; `resolve_modulation` is dark (see §3) |

### 3. Task 69's artifacts are untouched and dark by construction

- `e881808` does not touch `worker.rs`, `settings.rs`, `sqlite.rs`, or the `factory-discord` crate (the SILENT-packet path) — the other half of task 69.
- No `[[repos]]` entry carries a `[repos.modulation]` table (verified: the only uncommented 'modulation' mentions in `config/repos.toml` are the two protected-path globs), so `resolve_modulation` returns `Ok(None)` before any I/O: no `ModulationResolved` event, launch byte-identical. Even when recorded, `ModulationResolved` is a state no-op.
- The yolo path (`yolo_approve` → `store.approve_plan` with actor 'yolo'; the worker walk reads `settings.yolo_mode` per tick) is byte-identical to `cdc96b8`.

### 4. Test evidence at e881808

`cargo test --offline --workspace` at `e881808` (2026-12-24, planner container): 956 passed / 0 failed, exit 0 (15 test binaries + doctests). Includes all task-69 pinning tests — `flow::tests::yolo_approve_records_actor_yolo_and_noops_when_nothing_pending`, `worker::tests::yolo_mode_auto_approves_parked_plan_rows`, `repo::tests::yolo_mode_defaults_off_parses_true_and_rejects_typos`, `tests::cmd_status_prints_yolo_line_when_enabled` — plus `e881808`'s own modulation tests (34 factory-modulation crate tests, 4 repo config tests, 1 state no-op test, 2 flow shadow tests).

## Adjudication

**No regression in task 69's merged work.** The observation stands only as a file-overlap fact — `e881808c5716f8714fad74e61c79fa8fa68e9469` did touch 4 of PR #79's files after the merge; that fact is true and needs no correction. It does not indicate a behavior change: all four shared files changed insertions-only, task 69's code paths are byte-identical, the mechanism ships dark, and the suite is green. The 'land a fix' branch does not apply; the 'document' branch does.

## Change (deliverable)

One new file, nothing else:

`docs/factory/task-69/outcome-followup-adjudication.md` — `docs/factory/**` is not a protected path (the factory entry protects `docs/specs/**` only), so no protected-path declaration is needed. Required content:

1. Header: the trigger — task 69, PR #79, merge `cdc96b8` (2026-12-22); observed commit `e881808c5716f8714fad74e61c79fa8fa68e9469` (full sha required), PR #87 (2026-12-24); overlap k=4; window `outcome_watch_days = 7`. Add this task's own id/PR number if known at write time.
2. The per-file disposition table from §2 above (numstat + line cites).
3. Mechanism note: the detector is the specified file-overlap heuristic (12A §2; `docs/factory/task-65/plan.md`); cite the 14/19 systemic rate (Trilium note `Vov4fAn9TqVA`).
4. Evidence: the re-run workspace test command + its result line quoted verbatim (must show `0 failed`), naming task 69's pinning tests.
5. The adjudication sentence, verbatim: `Adjudication: no regression in task 69's merged work.`
6. Citations: task 69, PR #79, `cdc96b8`, `e881808c5716f8714fad74e61c79fa8fa68e9469`, PR #87, task 65/#66, 12A §2, and the two Trilium notes (`ndRWeHORXWNE` task-69 handoff, `Vov4fAn9TqVA` closeouts).
7. One owner-facing line: tightening the heuristic (minimum overlap count / semantic filter) would be a 12A §2 spec change — noted as an observation, deliberately out of scope here.

### Implementer verification before landing

1. Re-run the suite in your container (no docker — run cargo directly, per the task-65 precedent; registry-check form `cargo test --workspace --all-targets`, offline if the cache allows). Confirm 0 failures; quote the result in the record. If the re-run contradicts the adjudication (a real regression), stop and report it in the PR body — do not paper over it.
2. Spot-check `git show e881808 -- config/repos.toml crates/factory-cli/src/main.rs crates/factory-core/src/repo.rs crates/factory-orchestrator/src/flow.rs`: confirm insertions-only and the line cites above.
3. Confirm task 69's claims hold on your tree: `rg -n 'fn yolo_approve' crates/factory-orchestrator/src/flow.rs` and `rg -n '^yolo_mode = true' config/repos.toml`.
4. Do NOT run `make sync-trilium` — host-side only; `docs/` is a managed tree (`scripts/sync_trilium.py`), so the record auto-mirrors to `factory-docs/docs/` on the next host sync. Do not hand-write a Trilium mirror (`factory-docs/` is owned by the edit-safe sync).
5. No other file changes. Scope is the single record file.

## Context applied

- Trilium `notes/factory/` task-69 handoff (note `ndRWeHORXWNE`): task 69's scope (yolo plan auto-approval + SILENT Discord packets), merge facts (`cdc96b8`, owner merge + deploy), post-merge gaps — defines what 'task 69's work' is that could regress.
- Trilium `notes/factory/` closeouts 2026-12-23 (note `Vov4fAn9TqVA`): the 14/19 outcome-loop rate; task 69's row closed at `cdc96b8`.
- Repo: `docs/factory/task-65/plan.md` + `docs/specs/12A-orchestration-recovery.md` §2 (loop design + specified heuristic); `crates/factory-github/src/lib.rs:816` (detector); `config/repos.toml` factory entry (protected paths, `outcome_watch_days = 7`); `/skills/factory/SKILL.md` (gates, protected paths, sync-trilium rules).
- This container: full-history git (read-only) and the workspace test run at `e881808`.

## Assumptions

1. The task's 'document why the observed follow-up stands' branch applies — there is no regression to fix. The plan record plus this repo record are the documentation; no separate Trilium note is needed because `docs/` auto-mirrors on host sync, and the task container cannot run docker / `make sync-trilium`.
2. Detector-heuristic changes (minimum overlap count, semantic filter) are out of scope: the current behavior is specified (12A §2), and a change would be a protected spec edit (`docs/specs/**`) needing its own task + owner decision. Recorded as an owner observation inside the record file.
3. `docs/factory/**` is not protected (verified against the factory entry's `protected_paths`) → no protected-path declaration; tier1.

## Out of scope

- No code, config, CI, or workflow changes. `e881808` stands as merged. No changes to task 69's files. No changes to the outcome loop.

## Scope

- `docs/factory/task-69/outcome-followup-adjudication.md`

## Protected paths declared

- none

## Acceptance criteria

- A record file exists at docs/factory/task-69/outcome-followup-adjudication.md and cites task 69 and the full sha e881808c5716f8714fad74e61c79fa8fa68e9469
- The record dispositions each of the four overlapping files (config/repos.toml, crates/factory-cli/src/main.rs, crates/factory-core/src/repo.rs, crates/factory-orchestrator/src/flow.rs) against task 69's work
- The record states the adjudication verbatim: no regression in task 69's merged work
- The record quotes the re-run workspace test result showing 0 failed
- Task 69's intact-code claims hold at the committed head: yolo_approve present in crates/factory-orchestrator/src/flow.rs and yolo_mode = true present in config/repos.toml

## Criterion checks

- A record file exists at docs/factory/task-69/outcome-followup-adjudication.md and cites task 69 and the full sha e881808c5716f8714fad74e61c79fa8fa68e9469
  check: test -f docs/factory/task-69/outcome-followup-adjudication.md && grep -qi "task 69" docs/factory/task-69/outcome-followup-adjudication.md && grep -q "e881808c5716f8714fad74e61c79fa8fa68e9469" docs/factory/task-69/outcome-followup-adjudication.md
- The record dispositions each of the four overlapping files (config/repos.toml, crates/factory-cli/src/main.rs, crates/factory-core/src/repo.rs, crates/factory-orchestrator/src/flow.rs) against task 69's work
  check: for f in config/repos.toml crates/factory-cli/src/main.rs crates/factory-core/src/repo.rs crates/factory-orchestrator/src/flow.rs; do grep -qF "$f" docs/factory/task-69/outcome-followup-adjudication.md || exit 1; done
- The record states the adjudication verbatim: no regression in task 69's merged work
  check: grep -qF "no regression in task 69's merged work" docs/factory/task-69/outcome-followup-adjudication.md
- The record quotes the re-run workspace test result showing 0 failed
  check: grep -q "0 failed" docs/factory/task-69/outcome-followup-adjudication.md
- Task 69's intact-code claims hold at the committed head: yolo_approve present in crates/factory-orchestrator/src/flow.rs and yolo_mode = true present in config/repos.toml
  check: grep -q "pub(crate) fn yolo_approve" crates/factory-orchestrator/src/flow.rs && grep -q "^yolo_mode = true" config/repos.toml

