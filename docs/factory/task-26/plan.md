<!-- factory task 26 · plan-hash 842cfb83f43406c59d8e0a06653d2516a14a748c0aabbb1c7a30ef51e33b9550 · tier Tier3 -->

# Plan

# Fix the merge race: stale-head gate in the daemon's merge closeout

## Context

Task-17 incident (2026-12-08, discordmod PR #37): a fix batch pushed commit 77aed57 onto the PR branch at 22:01:08Z — `drive_implementation` step 6 (`crates/factory-orchestrator/src/flow.rs:1583-1627`) records it as `PrUpdated { head_sha }`, so `store.latest_head` holds the head the daemon last pushed. Moments later the PR was merged on GitHub against the pre-fix head b6bca65 (squash 7e16f0d), dropping the fix from master. The daemon's merge step then closed the row out without checking that the merged head was the head it had just pushed/verified.

Repo facts that pin the design:
- The daemon never calls the GitHub merge API (no merge method in `factory-github`; `git log --all -S` across all refs: nothing; 12A §9: "The daemon never merges; a human merges, on every repo"). The daemon's "merge" IS the merged closeout in `observe_merge` (`crates/factory-orchestrator/src/review.rs:396-520`): record `Merged { sha }`, close the task, revoke mints, factory-repo owner-gate guard + restart sentinel. The "PR merged at {sha} — task closed" line is review.rs:512; the AwaitingMerge drive is `worker.rs:1743-1747` (`observe_merge` also pre-runs in the PrOpen/CAR arm worker.rs:1726-1740 and the catch-all arm worker.rs:1749-1760).
- Today the merged branch computes `sha = pr.merge_sha.unwrap_or(pr.head_sha)` (review.rs:438) and closes out with ZERO head verification: a PR merged at a head that is not the recorded/pushed head is certified `Merged` anyway — the lost fix is never surfaced.
- The open-PR branch already reconciles head movement (`PrUpdated`, review.rs:417-436) — "adopt the new head" for still-open PRs exists and stays untouched.

## Design

All changes in `crates/factory-orchestrator/src/review.rs`.

1. **Split `observe_merge` into an IO shell + a decision half** (behavior-neutral; the module's own convention — "the IO drivers below do nothing a decision core could not replay"):
   - `observe_merge(cfg, deps, out)` keeps its exact signature and body up to the poll: `gh.pr_for_branch(...)` → `Option<PrState>`; `None` → `Waiting`. Then delegates.
   - New private `fn apply_merge_observation(cfg: &RepoConfig, store: &Store, task_id: u64, pr: &PrState, out: &mut dyn Write) -> Result<StepOutcome, FlowError>` holding everything after the poll (open-PR reconcile, closed-PR park, factory merge guard, merged closeout). Add `PrState` to the `factory_github` import (review.rs:30). Private fn — the in-module `mod tests` drives it directly, the way `guard_park_resume_closeout_through_the_store` drives the guard today. Worker call sites unchanged.

2. **Stale-head gate** in the merged branch of `apply_merge_observation`, after `sha` is computed and BEFORE the `cfg.is_factory` guard and the closeout:
   - `let recorded = store.latest_head(task_id)?` → `Option<(pr_number, head_sha)>` (latest `PrCreated`/`PrUpdated` head = the head the daemon last recorded/pushed; sqlite.rs:1522).
   - Verified ⟺ `recorded` is `Some` and its `head_sha == pr.head_sha` (the PR's current head as GitHub reports it — for a merged PR, the head the merge consumed).
   - **Mismatch or no recorded head** → `writeln!` one loud warning and `return Ok(StepOutcome::Waiting)`: no closeout events, no `Merged`, no guard park, no token revoke, no state change. Warning names the task, PR number, the merged head, the merge commit (when present), the last recorded/pushed head, that the row stays `AwaitingMerge`, and the human verbs (takeover/resume/cancel). Next tick re-evaluates: transient GitHub head lag converges; a permanent mismatch stays loud until a human acts. The warning repeats per tick deliberately (15s default poll) — a stuck integrity anomaly must not go quiet; precedent: the latched daemon "keeps printing" (worker.rs:1455).
   - **Match** → today's path unchanged (factory guard, `merged_closeout`, revoke, "PR merged at {sha} — task closed").
   - Gate-before-guard rationale: the guard's packet promises "resume applies this closeout" — a lie on a stale head — and the resumed-apply path must hit the same gate. Factory repo + mismatch = warn + defer (no park).

3. **Unchanged**: open-PR head reconcile (adopt-new-head via `PrUpdated`; the review chain re-runs per-head on the next PrOpen/CAR drive), closed-unmerged park, factory merge guard phases, `merged_closeout`, state machine, event enum, worker arms, CLI.

## Files to touch

- `crates/factory-orchestrator/src/review.rs` (only file):
  - import `PrState`;
  - `observe_merge` → IO shell + private `apply_merge_observation`;
  - stale-head gate + warning line in the merged branch;
  - update the `observe_merge` doc comment (contract §7) to name the stale-head gate and the task-17 incident (2026-12-08, PR #37: pushed 77aed57, merged at b6bca65, squash 7e16f0d dropped the fix — recovered by hand as 86df14d);
  - new tests in `mod tests`.

## Test strategy (failing test first)

Follow the existing store-driven convention (`guard_park_resume_closeout_through_the_store`, review.rs:2069: temp sqlite store, `store.record` walks, `factory_core::repo::parse_registry` for `RepoConfig`).

1. **`stale_head_at_merge_defers_the_closeout`** (the race test — written and run RED before the gate is added):
   - Walk a fresh-store task mirroring the incident: `PlanningStarted`/`PlanGenerated`/`PlanApproved`/`ImplementationStarted` → `PrCreated { pr_number: 37, head_sha: b6bca65… }` (→ PrOpen) → `CiStarted { b6bca65… }` (→ CAR) → `ReviewStarted { b6bca65… }` → `FindingsConsolidated { blocking: 1 }` (→ Implementing; round 1 < MAX_REVIEW_ROUNDS=3) → `PrUpdated { head_sha: 77aed57… }` (fix-batch push; → PrOpen; now `latest_head` = (37, 77aed57)) → `CiStarted { 77aed57… }` (→ CAR) → `ReviewStarted { 77aed57… }` → `FindingsConsolidated { blocking: 0 }` (→ AwaitingMerge).
   - Scripted `PrState { number: 37, head_sha: b6bca65…, merged: true, closed: true, merge_sha: Some(7e16f0d…) }`, non-factory cfg.
   - Call `apply_merge_observation`. Assert: outcome `Waiting`; `store.project().state == AwaitingMerge`; `store.replay()` contains no `TaskEvent::Merged`; `out` names both heads and the deferral.
   - Without the gate the closeout walks the row to `Merged` → the assertions fail. With the gate → pass.
2. **`matching_head_at_merge_closes_the_row_exactly_as_today`** (happy path, pins today's behavior): simpler walk to `AwaitingMerge` at head H (`PrCreated{H}` → `CiStarted` → `ReviewStarted` → `FindingsConsolidated{blocking: 0}`); `PrState { merged: true, head_sha: H, merge_sha: Some(M) }`. Assert: `StepOutcome::Merged`, state `Merged`, `out` contains "PR merged at {M} — task closed" and the token-revoke line, replay ends in `Merged { sha: M }`.
3. Cheap siblings (recommended, same helpers): no recorded head (`latest_head == None`) → defer + warn; factory-repo cfg + mismatch → defer with NO `Escalated` park (guard untouched on stale heads).

## Verification

- `cargo test -p factory-orchestrator stale_head` — red before the gate commit, green after (keep the two steps as separate commits so the red run is evidence).
- Workspace gates green: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --all-targets` (repo gate runner is the Makefile container path; cargo 1.100 is also present on the host).
- Existing observer tests stay green unchanged (`a_merged_pr_closes_the_row_from_every_state_with_a_pr`, `merged_closeout_records_the_real_pr_number_in_the_row`, `guard_park_resume_closeout_through_the_store`, closed-PR park tests) — they drive `merged_closeout`/phase fns directly, not the gated branch.

## Assumptions (for the approval gate)

1. "Merge step" = `observe_merge`'s merged closeout: the daemon has no GitHub merge API call anywhere in history (verified across all refs), so the task's "verify the PR current head equals the head the daemon last recorded/pushed" maps to `pr.head_sha` vs `store.latest_head` inside the merged branch; "the daemon merged PR #37" = the closeout certified it.
2. Mismatch on an already-merged PR DEFERS (warn + `Waiting`, row stays `AwaitingMerge`) rather than parks/escalates or re-runs the chain: a merged PR's head is frozen, so re-review is meaningless and defer is the only honest reconcile; no new `TaskEvent` variant, no state-machine change. The per-tick warning repetition is deliberate (loud stuck-anomaly; 15s cadence).
3. No recorded head fails closed (defer + warn) — unreachable in production (the worker gates headless rows out of `observe_merge`; every PR state carries a head), kept fail-closed for defense.
4. Head movement while a row sits in `AwaitingMerge` still does not re-run the review chain (no `PrUpdated` apply arm from `AwaitingMerge`); out of scope — the gate converts that case from a silent stale merge into a loud defer.
5. No docs/specs edits (they are protected paths and not required by acceptance); the incident reference lives in the `observe_merge` doc comment. A 12A §9 note is an optional follow-up.
6. No `config/repos.toml` change — the plan touches only `crates/factory-orchestrator/src/review.rs`, whose matched protected pattern is `crates/factory-orchestrator/**` (declared below; self-modification gate is `true` in `[settings]`).

## Scope

- `crates/factory-orchestrator/src/review.rs`

## Protected paths declared

- `crates/factory-orchestrator/**`

## Acceptance criteria

- A stale-head-at-merge race test exists that walks a task to AwaitingMerge with latest_head = the fix-batch head, scripts a merged PR whose head differs, and asserts the merge step does NOT proceed: outcome Waiting, row stays AwaitingMerge, no Merged event in the replay, warning names both heads; the test fails without the gate and passes with it.
- Happy-path test: merged PR whose head equals the recorded head closes exactly as today — StepOutcome::Merged, row Merged, 'PR merged at {sha} — task closed' printed, token-revoke line printed, replay ends in Merged{sha}.
- observe_merge's public signature and the worker's three call sites are unchanged; open-PR head reconciliation and closed-unmerged parking behavior are unchanged; no new TaskEvent variants, no factory-core/state.rs changes, no new GitHub API methods.
- cargo fmt --all -- --check, cargo clippy --workspace --all-targets -- -D warnings, and cargo test --workspace --all-targets all pass.
- The gate fires before the factory merge guard and the closeout: on a factory repo with a mismatched merged head the row is deferred with a warning and no Escalated park; the guard and closeout run unchanged when heads match.

## Scope extension (approved drift)

- `.gitignore`
- `.omp/skills/factory/SKILL.md`
- `AGENTS.md`
- `Makefile`
- `README.md`
- `RewritePlan.md`
- `compose.yaml`
- `config/repos.toml`
- `crates/factory-agent/src/pr_agent.rs`
- `crates/factory-core/src/budget.rs`
- `crates/factory-core/src/event.rs`
- `crates/factory-github/src/lib.rs`
- `crates/factory-orchestrator/src/flow.rs`
- `crates/factory-orchestrator/src/worker.rs`
- `docs/onboarding/discordmod.md`
- `docs/ops-quarterly.md`
- `docs/specs/12A-orchestration-recovery.md`
- `docs/usage-examples.md`
- `plans/caddy-edge-plan-2026-12-08.md`
- `plans/factory-tui-plan-2026-12-08.md`
- `scripts/judge_laya.py`
- `scripts/judge_openjev.py`
- `scripts/run_eval.py`
- `scripts/sync_vault.py`

## Scope extension (approved drift)

- `crates/factory-tui/src/md.rs`
- `pr-assets/stale-head-gate/stale-head-gate.svg`

