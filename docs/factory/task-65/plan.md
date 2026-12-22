<!-- factory task 65 · plan-hash e3dfb397218b896566111b309d21edb74f2a9bc2868eaafa1d36961b1175819b · tier Tier3 -->

# Add factory followup: outcome regressions propose follow-up tasks

## Plan

# Close gap 11 (P3), first slice: one closed actuator loop — outcome regression → proposed follow-up task behind a human verb

## Context

Gap 11 (`research/software-factory-talk-gap-report-2026-12-14.md:161-165`): eval/judge, spot audits, drift/overhead instruments all *inform the operator*; none acts. The report's own P1.4 notes the back end of a loop already exists: the 7-day outcome watch (`crates/factory-orchestrator/src/worker.rs:2298` `observe_merged_outcomes`) probes merged PRs daily, appends `OutcomeRegression` (`crates/factory-core/src/event.rs:129`, a no-op self-loop out of `Merged`, dedup `outcome:{task}:{sha}` per `crates/factory-core/src/event.rs:195`), writes an `outcome_regression` escalation packet (`worker.rs:2375`), and prints `OUTCOME-REGRESSION task N`. `factory status` counts regressed/merged (`crates/factory-cli/src/main.rs:865-872`) and its line says it outright: "the packet is the handle a human pulls" — pulling it means hand-composing a new `factory run` prompt. The loop stops at the packet.

Applied context: repo `AGENTS.md` iron rules (new events go through the event enum, never side channels; tests are the contract, in-container via `make test`); Trilium `notes/factory/handoffs/task-44-model-selection-handoff-2026-12-15.md` (pipeline conventions: branch `factory/task-NN`, hash-approved plan, `make test` in-container); `docs/specs/12A-orchestration-recovery.md:36-37,72` (terminal-state contract: "follow-up work is a new task"; `OutcomeRegression` is today "the only event legal from a terminal state").

## Chosen slice (decision, not assumption)

Of the task's two examples, **OutcomeRegression → follow-up task** is the strictly minimal actuator: the observation event, the dedup machinery, the packet, task creation (`Store::create_task`, `crates/factory-store/src/sqlite.rs:401`), and the whole downstream pipeline (daemon plans `Received` rows — `worker.rs:1977` `drive_plan_cycle` — then the existing human plan approval and owner-gated merge) all already exist. The alternative (spot-audit finding → review-guide amendment PR) would need a new findings→proposal channel plus an editorial task against `review-guide/`; deferred (see Non-goals).

The loop, after this slice:

```mermaid
flowchart LR
  W["outcome watcher\n(existing, worker.rs)"] -->|"OutcomeRegression event\n+ packet"| R["regressed row\n(Merged, terminal)"]
  R -->|"factory followups\n(new: list proposals)"| H{{"human"}}
  H -->|"factory followup N\n(new: approval gate)"| C["create_task +\nFollowUpProposed event\n(dedup followup:N)"]
  C -->|"Received row"| D["daemon plan cycle\n(existing)"]
  D --> A["plan approval\n(existing human gate)"]
  A --> M["implement/review/merge\n(existing)"]
  M -->|"watch window"| W
```

Every act leaves a mechanical record; the human gates are the verb invocation (task creation stays human — daemon-auto-created tasks are gap P1.4's front door, a different gap) plus the existing plan-approval and merge gates.

## Design

### 1. New event: `FollowUpProposed { followup_task_id: u64 }` (factory-core)

- `crates/factory-core/src/event.rs`: new variant after `OutcomeRegression` (~line 135). Doc: the outcome loop's actuator record — a human ran `factory followup` on this regressed task and the proposal became task `followup_task_id`; like `OutcomeRegression`, a no-op self-transition from `Merged`, never un-closes; dedup `followup:{task_id}` (one proposal per regressed task), enforced by the existing `UNIQUE(dedup_key)` index. Update the `OutcomeRegression` doc block ("The only event legal on a terminal state" → the two Merged-only no-ops).
- `crates/factory-core/src/state.rs`: add the `event_name` arm (`FollowUpProposed { .. } => "FollowUpProposed"`, ~line 152); extend the terminal guard at ~line 165 from `matches!(event, TaskEvent::OutcomeRegression { .. })` to also admit `FollowUpProposed`, Merged-only, updating the guard comment. Everything else is compile-/test-enforced: non-terminal states hit the matrix `Invalid` arm, `Cancelled`/`Rejected` hit `TransitionError::Terminal` — exactly `OutcomeRegression`'s shape today.
- Wire format: additive internally-tagged variant; old logs replay unchanged; `factory export laya` serializes the whole event array (`main.rs:1210`) so proposals become visible to the judge with zero export changes (`scripts/judge_openjev.py` counts specific types, ignores others).

### 2. New CLI verbs (factory-cli — not a protected crate)

`Command::Followups` and `Command::Followup { task: u64, #[arg(long)] config: Option<PathBuf> }`, dispatched in `main()` (~line 1719). Both store+registry only — no GitHub credential, ssh key, prompts dir, or traces dir.

**`factory followups`** (list; pure log walk, no registry read): for each `TaskRow` with `state == Merged` (`Store::all_tasks`), `Store::replay` the row; if it carries ≥1 `OutcomeRegression` and no `FollowUpProposed`, print a proposal block: task id, repo, every observation (`Recorded.at`, sha, summary), and the drafted prompt (below); end each with `propose: factory followup {id}`. Empty case prints `no pending follow-up proposals`. No new store SQL — `all_tasks`/`replay`/`task_prompt` suffice (same walk shape as `observe_merged_outcomes`).

**`factory followup <task>`** (act = the human approval gate), ordered so nothing is written before every gate passes (mirrors `cmd_run`, `main.rs:411-427`):
1. Registry: `read_registry_text(config)` → `parse_registry` → `find(row.repo)` → `schedulable(load_settings(text), cfg)`; die with the operator-facing reason on any failure. (Required because the claim walk skips unknown-repo and unschedulable rows forever — `worker.rs:1857-1877` — so a task created against them would be a zombie.)
2. Load the row (`all_tasks`); die if absent or `state != Merged`.
3. Replay: die if zero `OutcomeRegression` events; if a `FollowUpProposed` exists, print `task {orig}: follow-up already proposed as task {n}` and exit 0 (idempotent re-run, the `cmd_cancel` pattern) — no second task.
4. Compose the prompt (below); `Store::create_task(prompt, repo)` → new id (die on error, before any proposal marker).
5. `Store::record(orig, FollowUpProposed { followup_task_id: new_id }, "followup:{orig}")`. `Ok(false)` means a concurrent verb won the dedup race: print the created task id first, then die loudly (`keep it or factory cancel {id}`) — no rollback primitive exists; single-operator race, human resolves.
6. Print: `task {orig}: follow-up proposed as task {new} ({repo}) — the daemon plans it next tick; it parks for plan approval (factory approve {new})`.

**Drafted prompt** (mechanical; the planner gets context via Trilium/repo as always, but the prompt is self-contained):

```
Follow-up for task {orig} ({repo}): post-merge outcome regression.

Observations on task {orig}:
- {at} ({observed_sha}): {summary}

Original task prompt:
{original_prompt}

Investigate the regression and ship the fix.
```

(`original_prompt` from `Store::task_prompt`, `sqlite.rs:1692`; all observations listed — normally one.)

### 3. Status line + docs

- `main.rs:871`: extend the outcome aggregate line to name the actuator ("...; propagate with `factory followups` / `factory followup <task>` — the Merged row stays terminal"); update the pinned test at `main.rs:2416` to assert the new phrasing.
- `docs/specs/12A-orchestration-recovery.md`: terminal preamble (lines 36-37) and §1 event table (line 72's "only event" wording + a new `FollowUpProposed` row); §6 dedup-key mentions gain `followup:{task_id}`.
- `docs/usage-examples.md` §10 outcome bullet (lines ~196-197): name the verbs; "no verb reopens them" stays true.

## Files to touch

| File | Change |
|---|---|
| `crates/factory-core/src/event.rs` | `FollowUpProposed` variant + doc updates + roundtrip test |
| `crates/factory-core/src/state.rs` | name arm, terminal-guard extension, comment, legality test |
| `crates/factory-cli/src/main.rs` | two subcommands, two cmd fns, dispatch, status line + pinned test, fixture tests |
| `docs/specs/12A-orchestration-recovery.md` | event table + terminal wording + dedup key |
| `docs/usage-examples.md` | §10 outcome bullet |

**Not touched** (deliberate): `factory-store` (every needed API exists — `create_task`, `record`, `replay`, `task_prompt`, `all_tasks`, `outcome_stats`; no schema change, no migration), `factory-orchestrator` (daemon unchanged — the follow-up row flows through the existing planning arm), `factory-github`, Makefile, compose, TUI, Discord bridge.

## Non-goals (recorded follow-ups)

- Spot-audit → review-guide-amendment loop (the task's other example): needs a findings→proposal channel and editorial judgment on `review-guide/`; the outcome loop is the minimal first actuator.
- Discord/TUI surfacing of proposals: the `notifications` outbox kinds and bridge embed mapping are separate surface; today the daemon's `OUTCOME-REGRESSION` print + `factory status` remain the notification path.
- Per-observation dedup (`followup:{task}:{sha}`): one proposal per regressed task for this slice; later regressions on the same task still ride the existing packet/status/Laya surfaces, and a human can `factory run` manually.
- Daemon-auto-created tasks (gap P1.4 front door) — explicitly out; task creation stays human.
- `factory followup --note` free-text steering: the plan stage already gives the human the steerable surface (planner Q&A, plan approval); the verb stays thin.

## Test strategy (all in-container, `make test`)

- **factory-core/event.rs**: `follow_up_proposed_serde_roundtrip` mirroring `outcome_regression_serde_roundtrip` (type tag `follow_up_proposed`, payload roundtrip).
- **factory-core/state.rs**: `follow_up_proposed_is_a_merged_self_loop_only` mirroring `outcome_regression_is_a_merged_self_loop_only` (state.rs:929): no-op from `Merged`, repeated events no-op, `Invalid(state, "FollowUpProposed")` from every non-terminal state, `Terminal` from `Cancelled`.
- **factory-cli** (temp-store fixtures per the `cmd_status_prints_the_effective_spec_line` pattern, `main.rs:2368`; seed a merged row by walking `store.record` events to `Merged`, then append `OutcomeRegression` + `write_escalation` like the watcher does):
  1. `cmd_followup` creates the task: new row exists, `task_prompt(new)` contains the original prompt, both observation summaries, and `task {orig}`; regressed row's replay carries `FollowUpProposed { followup_task_id: new }`.
  2. Second `cmd_followup` prints "already proposed", task count unchanged.
  3. `cmd_followups` lists the pending proposal with its draft; excludes proposed rows, non-merged rows, regression-free rows; empty store → "no pending follow-up proposals".
  4. Refusals (no writes): unknown id; non-Merged row; Merged without regression; repo absent from fixture registry; closed `self_modification` gate against an `is_factory` fixture entry (registry fixture per `repo.rs` tests).
  5. Status test updated: outcome line names the verbs.
- Gates: `make fmt` + `make clippy` (CI runs `--check` / `-Dwarnings`).

## Assumptions (for the approval gate)

1. **Gate placement**: the verb invocation is the approval gate (proposal → task); the existing human plan approval and owner-gated merge remain downstream. Daemon-auto-proposal was rejected: task creation is human-only today, and auto-creating tasks is gap P1.4's front door.
2. **One proposal per regressed task** (`followup:{task_id}` dedup), not per observed SHA.
3. **Event name/shape**: `FollowUpProposed { followup_task_id }` on the regressed row, Merged-only no-op; additive serde variant, backward-compatible.
4. **Verb names**: `factory followups` / `factory followup <task>` (clap kebab, matching the terse-verb style).
5. The follow-up task is planned by the daemon on the next tick (no interactive lease like `cmd_run`); it parks at `AwaitingPlanApproval` — the same daemon-mode path `cmd_answer`'s note describes.
6. `docs/specs/**` and `crates/factory-core/**` are protected in the factory's own registry entry (`config/repos.toml`) — this plan touches both, hence Tier 3; `crates/factory-cli/**` and `docs/usage-examples.md` are not protected.
7. Post-merge upkeep: `make sync-trilium` on the host refreshes the `factory-docs/` mirror for the 12A/usage-examples edits (operator step, not a task-container check).

## Verification evidence

1. `make test` (container, `factory-runner-rust:local`): workspace green including the five new/updated test groups above.
2. `make clippy` + `make fmt`: clean.
3. Fixture proof (CLI tests are the live surface — temp DB, no production state touched): the act-then-re-run and list-before/after assertions above; optionally a manual drill against a throwaway `FACTORY_DB` via the built binary (`followups` empty → seed → `followup` → `followups` empty → new row `Received`), never against the daemon's shared volume.
4. `git diff` surface matches the five-file table; no `factory-store`/`factory-orchestrator` edits.

## Protected-path deltas (Tier 3)

- `crates/factory-core/**` — new event variant + state-machine arm (the factory's rule set: event enum, state machine).
- `docs/specs/**` — 12A event table/terminal wording.

The plan deliberately keeps the daemon, store schema, and every gate untouched: the only new state is one additive event and one human verb, both riding existing machinery.

## Scope

- `crates/factory-core/src/event.rs`
- `crates/factory-core/src/state.rs`
- `crates/factory-cli/src/main.rs`
- `docs/specs/12A-orchestration-recovery.md`
- `docs/usage-examples.md`

## Protected paths declared

- `crates/factory-core/**`
- `docs/specs/**`

## Acceptance criteria

- make test green in-container, including: follow_up_proposed_serde_roundtrip; follow_up_proposed_is_a_merged_self_loop_only (no-op from Merged only, Invalid elsewhere, Terminal from Cancelled); CLI fixture tests for followup/followups
- make fmt and make clippy clean (CI runs fmt --check, clippy -Dwarnings)
- factory followup <task> on a Merged row carrying an OutcomeRegression event creates a task in the same repo whose prompt contains the original task prompt and every observation summary, and appends FollowUpProposed { followup_task_id: <new> } to the regressed row under dedup key followup:<task>
- re-running factory followup on the same task prints the existing follow-up task id and creates nothing (task count unchanged)
- factory followups lists regressed-but-unproposed tasks with the drafted prompt, excludes proposed/non-merged/regression-free rows, and prints 'no pending follow-up proposals' on an empty store
- factory followup refuses with an operator-facing reason and writes nothing when: task id unknown, row not Merged, no OutcomeRegression event, repo absent from the registry, or the self_modification gate is closed for the row's repo
- the status outcome aggregate line names the new verbs and the pinned test at crates/factory-cli/src/main.rs asserts the new phrasing
- docs/specs/12A-orchestration-recovery.md event table carries a FollowUpProposed row and the 'only event legal from a terminal state' wording (event.rs doc + 12A) is updated; usage-examples.md §10 names the verbs
- no changes to factory-store, factory-orchestrator, factory-github, Makefile, or compose; the follow-up task reaches AwaitingPlanApproval via the existing daemon planning arm (existing worker planning tests still pass)

