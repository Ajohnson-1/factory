<!-- factory task 51 · plan-hash 61420e39c45de4ba70baa8af5aef73776127f6f32e8614ba9005b10a0089a959 · tier Tier3 -->

# Auto-create prioritized follow-up tasks from outcome regressions

## Plan

# Close gap 4 (P1): outcome regressions auto-create prioritized follow-up tasks

## Context

Gap report P1.4 (`research/software-factory-talk-gap-report-2026-12-14.md:104-111`): tasks originate only as human prompts (`factory-cli/src/main.rs:457` `cmd_run`, `factory-discord/src/bridge.rs:397` `/run`), claimed FIFO by `ORDER BY id` (`crates/factory-store/src/sqlite.rs:515-526` `open_tasks`, `config/repos.toml:11-16`, cap 4). The back-end half exists — the 7-day outcome watch (`repo.rs:127-136` `outcome_watch_days`, `event.rs:123-132` `OutcomeRegression`, `worker.rs:2300-2388` `observe_merged_outcomes`) — but its observations feed the Laya labels (`sqlite.rs:1141` `outcome_stats`, `main.rs:858-872`) and an escalation packet, and **never create follow-up work**. The live handoff confirms the manual tax: Trilium `notes/factory/handoffs/m5-next-2026-12-03.md` item 3 has the owner hand-triaging the sensor's first findings ("ack/escalate per packet").

This slice closes the loop for **one signal source: the outcome regression watch**.

## Decision 1 — signal source: outcome regressions, not GitHub issues

- The signal already exists and is computed daily: `GitHubOutcomeProbe` → `detect_outcome_regression` (`factory-github/src/lib.rs:816`) over the PR's changed files vs commits landed since merge, classified `revert` / `follow-up fix`. Zero new external API surface, credentials, egress, polling loops, or config files.
- GitHub issues would require a new `GitHub::list_issues` client, an issue→priority policy, label conventions, issue-number dedup, and a per-repo watch list — a large external contract no repo in `config/repos.toml` uses today. The report lists it only as an example ("e.g."); the loop-closing source is the regression watch.
- The live evidence (handoff item 3) shows regressions are the one signal with proven operator demand.

## Decision 2 — no new state; the human gate is plan approval

A "Proposed" state is **not needed** (the task says "if needed"): every task — human- or machine-created — parks at `AwaitingPlanApproval` and requires a human `PlanApproved` (`state.rs:207`) before any implementation, with a `NOTIFY_PLAN` Discord ping (`sqlite.rs:2211-2218`) when it arrives. A follow-up task cannot reach a container without a human decision. Adding a state would touch the protected state machine, event enum, 12A, TUI, and Discord verbs for marginal gain. Human visibility of creation: a `FOLLOWUP-CREATED` daemon log line, the row in `factory status` / TUI board (prompt visible in the TUI Events tab via `TaskCreated`), and the source task's existing `outcome_regression` packet.

## Decision 3 — prioritization via a `priority` column

"Prioritized" must be mechanically real, not prompt text: add `tasks.priority INTEGER NOT NULL DEFAULT 0` (higher = claimed sooner); follow-ups get `1`. `open_tasks()` becomes `ORDER BY priority DESC, id`. Within equal priority, FIFO-by-id is untouched — the pinned test `claim_cap_finishes_in_flight_rows_before_starting_new_ones` (`worker.rs:5538`) stays green unchanged. Interaction with the owner's 2026-12-10 "finish in-flight first" decision (`repos.toml:11-16`): ordering only allocates *leftover claim-cap credit* at the claim boundary; in-flight rows keep their leases and finish their drives — nothing is interrupted. A regression means shipped work is broken now, which outranks queued new work; starvation is bounded (one follow-up per regressed source, rare signal).

## Decision 4 — at most one auto-follow-up per source task (loop guard)

Hazard: the follow-up's own merge commit touches the source PR's files, so within the source's 7-day window the watcher re-observes it as a "follow-up fix" regression (`detect_outcome_regression` classifies any non-revert touching commit that way). Without a guard, each generated task's merge spawns another observation and another task. Guard: `tasks.origin_task_id INTEGER` (NULL = human task) with a **partial UNIQUE index** (`WHERE origin_task_id IS NOT NULL`) — at most one auto follow-up per source, enforced at insert time (12A §6 discipline: duplicates die at insert, not handling). Consequence: a *second distinct* regression on the same source (e.g. a revert-after-fix) still appends its `OutcomeRegression` event + packet exactly as today (existing behavior, unchanged) but creates no task — deeper triage stays human-mediated in this first slice. The follow-up's own watch is unaffected (its `merged_at` bounds its candidates; the original offender predates it).

## Design

```mermaid
flowchart TD
  M["Merged task S"] -->|"daily within outcome_watch_days"| P["OutcomeProbe.observe"]
  P -->|"Some sha + summary"| E["append OutcomeRegression event<br/>dedup outcome:S:sha — unchanged"]
  E --> K["escalation packet — unchanged"]
  P -->|"Some sha + summary"| F["create_followup_task S→F<br/>origin UNIQUE: one per source<br/>priority 1, state Received"]
  F --> W["tick walk: ORDER BY priority DESC, id"]
  W --> PL["daemon planner cycle (14A v2)"]
  PL --> AP["AwaitingPlanApproval<br/>human gate + Discord NOTIFY_PLAN"]
  AP -->|approve| IM["Implement → PR → merge"]
  F -.->|"F's own merge re-observed on S<br/>(blocked by origin guard)"| P
```

### `crates/factory-store/src/sqlite.rs`

1. `DDL_TASKS`: add `priority INTEGER NOT NULL DEFAULT 0`, `origin_task_id INTEGER`, and `CREATE UNIQUE INDEX IF NOT EXISTS tasks_origin_task_id_uq ON tasks(origin_task_id) WHERE origin_task_id IS NOT NULL` (the DDL batch is idempotent on every open; fresh DBs get all three).
2. `TASK_ADDED_COLUMNS` (`sqlite.rs:187-200`): add the `priority` ALTER (backfills 0); `migrate_tasks` additionally executes the `CREATE UNIQUE INDEX IF NOT EXISTS` (old DBs have zero non-NULL origins, so the partial index builds cleanly). Same pattern as the M3/M4 migrations.
3. `create_followup_task(&self, prompt, repo, origin_task_id, origin_dedup_key) -> Result<Option<u64>>`: one transaction — INSERT the tasks row (`state=Received`, `priority=1`, `origin_task_id`); UNIQUE collision on origin ⇒ rollback ⇒ `Ok(None)`; INSERT the `TaskCreated` event with the deterministic `followup:{source_task}:{observed_sha}` dedup key; commit. The event payload shape is unchanged (`prompt` + `repo`) — **no new event variant, no state-machine change, factory-core untouched**. Precedent for a non-event-derived tasks column: `pr_url`, `ci_reruns`, `created_at`.
4. `open_tasks()`: `ORDER BY priority DESC, id`. `all_tasks()`/`TaskRow`/`outcome_stats`/exports unchanged (the Laya dataset contract is byte-identical).

### `crates/factory-orchestrator/src/worker.rs`

5. In `observe_merged_outcomes`'s `Ok(Some((observed_sha, summary)))` arm (`worker.rs:2367-2383`), after the existing append-gated packet block, attempt follow-up creation **on every `Some` observation, regardless of `append_event`'s boolean**:
   - prompt from a pure helper `followup_prompt(source_task, pr_number, &observed_sha, &summary)`: self-contained for the planner — names the source task, PR number, full observed sha, the one-line summary, and the ask (investigate what regressed on the merged work; land a fix or document why the observed follow-up stands; cite source + sha). No agent judgment in the string.
   - `Some(new_id)` ⇒ print `FOLLOWUP-CREATED task {new_id} for task {id}: {summary}`. `None` ⇒ silent (restart re-observation, or a second observation on a source that already has its follow-up).
   - Why attempt on collided appends too: this is a 12A §7 idempotent side effect (check-exists-before-create; any replay lands on the existing artifact), not a §6 event consequence. It closes the crash window — event appended, crash before task creation, restart ⇒ probe re-runs (the `outcome_seen` day-stamp is process-local), the append dedups, the origin guard is still free, the follow-up gets created; retried daily until the 7-day window closes.
   - Store errors propagate with `?` like `append_event` (tick retry); the event + packet path stays exactly as today.
   - Gating unchanged: registered repo, projection `Merged`, `outcome_watch_days > 0`. **No new config keys** — the watch window is the opt-out (0 opts out of everything, existing 12A §2 semantics). The factory's own registry entry stays subject to the existing `schedulable` refusal at claim time (`worker.rs:1872`).

### `crates/factory-cli/src/main.rs` (unprotected)

6. Update the outcome aggregate line (`main.rs:869-872`): keep the counts, add that each observed regression now auto-creates one prioritized follow-up task per source; the "a Merged row is terminal and no verb reopens it" fact stays true.

### `docs/specs/12A-orchestration-recovery.md` (protected)

7. §2 `OutcomeRegression` row: follow-up creation + one-per-source guard. §6/§7: the `followup:{source_task}:{observed_sha}` event key (identity) and the `tasks.origin_task_id` partial UNIQUE index (consequence guard); `priority` column + `open_tasks` ordering. AGENTS.md rule: behavior change updates repo docs in the same change.

## Test strategy (in-container `make test`; failing-then-green per AGENTS.md rule 5)

**factory-store** (extend the `open_migrates_the_m2_task_shape` pattern, `sqlite.rs:3999`):
- follow-up creation: `Some(id)`, projection `Received`, priority 1, origin set, `TaskCreated` event with the dedup key, `verify_projection` holds.
- origin dedup: second call for the same origin ⇒ `None`, exactly one row (different dedup key too — the guard is origin, not the event key).
- migration: pre-change DB shape opens with `priority` backfilled 0, `origin_task_id` NULL, unique index present; two follow-ups for different origins both land.
- `open_tasks` order: follow-up precedes older priority-0 rows; equal priority ⇒ id order (pins the FIFO invariant).

**factory-orchestrator** (reuse `temp_store` / `outcome_worker` / `ScriptedProbe` / `outcome_now`, `worker.rs:4220-4390` — no network, no docker):
- regression observed ⇒ exactly one follow-up row (Received, priority 1, origin = source, prompt names source/PR/sha/summary) + `FOLLOWUP-CREATED` log line + the event and packet still fire as today.
- restart shape (fresh worker over the same DB, probe answers `Some` again) ⇒ no second task; probe call count proves the re-observation happened.
- second distinct sha on the same source ⇒ new `OutcomeRegression` event on the source (existing behavior) but no second task.
- `outcome_watch_days = 0` ⇒ no probe, no event, no task (existing opt-out extended).
- tick walk: the follow-up claims before an older priority-0 row; `claim_cap_finishes_in_flight_rows_before_starting_new_ones` and the existing outcome tests stay green unchanged.

**factory-cli**: existing status tests updated for the new aggregate line.

Verification evidence: `make test` green (fmt `--check`, clippy `-D warnings`, `test --workspace --all-targets`) with the named new tests present; PR body carries the `Protected paths:` marker (handoff rule 3).

## Assumptions (for the approval gate)

1. Signal source = outcome regressions; GitHub issues explicitly out of scope for this slice.
2. No new "Proposed" state — plan approval + merge are the human gates; creation visibility is the log line, `factory status`, TUI Events tab, and the source's packet.
3. At most one auto follow-up per source task. Deeper loops (revert-after-fix) keep today's event+packet behavior for human triage. Rejected alternative: excluding factory-merged shas from `detect_outcome_regression` — semantically cleaner but changes the Laya label contract and the detector's pure-function signature; revisit if the guard proves too coarse.
4. Priority ordering affects only claim-boundary credit allocation; in-flight completion and the owner's cap decision are untouched.
5. No new registry keys; `outcome_watch_days = 0` is the opt-out. A dedicated auto-followup knob can come later if the operator wants observation without task creation.
6. Two sources regressed by the same offending sha each get their own follow-up (per-source origin); mild duplication is acceptable — a human gates each.

## Protected-path deltas

Touching: `crates/factory-store/**`, `crates/factory-orchestrator/**`, `docs/specs/**` (all protected per `config/repos.toml:127-150`) ⇒ **Tier 3**. `crates/factory-cli` is outside the protected set; `factory-core`, `config/repos.toml`, `Makefile`, `scripts/**` untouched.

## Scope

- `crates/factory-store/**`
- `crates/factory-orchestrator/**`
- `crates/factory-cli/src/main.rs`
- `docs/specs/12A-orchestration-recovery.md`

## Protected paths declared

- `crates/factory-store/**`
- `crates/factory-orchestrator/**`
- `docs/specs/**`

## Acceptance criteria

- make test green in-container: cargo fmt --all -- --check, cargo clippy --workspace --all-targets -- -D warnings, cargo test --workspace --all-targets, including the named new tests
- A merged row with a scripted probe returning Some((sha, summary)) produces exactly one follow-up task: state Received, priority 1, origin_task_id = source id, prompt naming source task, PR number, observed sha and summary, plus a FOLLOWUP-CREATED daemon log line; the OutcomeRegression event and outcome_regression packet fire exactly as before
- Re-observation after restart (fresh worker, same DB) and redelivery with a different dedup key create no second follow-up for the same source; a second distinct-sha observation on the same source appends its outcome event but creates no task
- outcome_watch_days = 0 produces no probe, no event, and no follow-up (existing opt-out semantics unchanged)
- open_tasks returns follow-up rows before older priority-0 rows and id order within equal priority; claim_cap_finishes_in_flight_rows_before_starting_new_ones passes unmodified
- A pre-change tasks table opens and migrates: priority backfilled 0, origin_task_id NULL, partial unique index on origin_task_id present; create_followup_task for an existing origin returns None
- factory status prints the updated outcome aggregate line mentioning auto-created follow-ups; existing status tests updated accordingly
- No new TaskEvent variants, no new TaskState variants, no config/repos.toml changes, and no changes to Laya export output

## Scope extension (approved drift)

- `pr-assets/outcome-followups/loop.svg`

