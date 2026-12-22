<!-- factory task 73 · plan-hash a381fb47a0638e9df1186be2276590d984f2efc364d1d1e343a2bbcad7765f12 · tier Tier3 -->

# Close the factory merge-guard gap with a human-confirm reconcile act

## Plan

# Close the merge-guard reconciliation gap: human-confirm act closes human-merged factory PR rows to `Merged` from ANY non-terminal state

## 1. Context — what exists today (evidence)

**The merge observer** (`review.rs::observe_merge`/`apply_merge_observation`, review.rs:439-669) polls `pr_for_branch` (all-states, factory-github lib.rs:288), then: head verification against `store.latest_head` (STALE-HEAD defer, review.rs:557-584, unchanged here) → factory owner-gate (`cfg.is_factory`, review.rs:599-644: park `Escalated` under `m3:factory_merge_guard:{task}:{pr}`, packet written once on the appending park; `EscalationResume` AFTER the guard key flips `merge_guard_phase` to `Resumed` → next observe applies `merged_closeout`) → generic closeout (`merged_closeout`, review.rs:839-956, lands `Merged` from `Approved`/`Implementing`/`PrOpen`/`ChecksAndReview`/`AwaitingMerge`).

**Where the observer runs** — only from walk arms that schedule it:
- watch arm `PrOpen|ChecksAndReview|AwaitingMerge` (`TaskAction::Watch`, worker.rs:263-317, 2177-2204);
- catch-all arm (`Approved`/`Implementing`, worker.rs:2212-2237) which runs `observe_merge` FIRST and only dispatches `drive_implementation` when the poll is `NoPr|Open` (issue #36 gate, commit 85bdb7b, 2026-12-17 — predates task 69).

**The real gap** (verified against code, task 69 record: Trilium `notes/factory` → "task-69 (yolo+packets) …", post-merge section): `plan_for_task` returns `Skip("awaiting a human or a later milestone")` for every state outside {`Approved, Implementing, PrOpen, ChecksAndReview, AwaitingMerge, Received, Planning`}. A row sitting `Escalated` (any reason), `HumanTakeover`, `AwaitingAnswer`, or `AwaitingPlanApproval` when its factory PR is merged on GitHub is NEVER polled, so:
- no guard park, no packet, no closeout — the row has NO route to `Merged` (`reconciliation_verbs` offers only resume/abandon/cancel there, and `merged_closeout` has no `Escalated`/`HumanTakeover` arm — `apply` refuses `Merged` from them);
- task 69's row (`HumanTakeover`, PR #79 merge-committed at head 3c5c7ae == recorded head) was hand-stabilized; the operator reconciles it with the mechanism shipped here (`factory merge-confirm 69` → daemon folds forward). The row itself is OUT of scope to mutate (requirement 6).

**A note on the prompt's "walk dispatches Drive" shape**: for `Implementing`+merged the drive side effect is ALREADY gated (catch-all observe-first, worker.rs:2225-2236) — the spend gate (flow.rs:2756-2769) additionally requires `latest_head == None`, which a recorded-PR row never satisfies. The doomed-replay shape is dead at the side-effect level but UNPINNED as a contract (no test names the poll gate). This change extracts that gate into one named predicate both drive arms consult and pins it with a test, rather than adding a second polling layer (justification §3).

**The owner-gate hole (pre-existing)**: the guard park's escalations row reason is the string `factory_merge_guard` (review.rs:633), but the foreman act engine's `episode_gate` (acts.rs:349-381) blocks only on `security_finding`/pending-security/`HumanTakeover` — an autonomous foreman resume of a diagnosed `factory_merge_guard` episode would append `EscalationResume` → next observe applies the closeout with NO human act. Requirement 2 ("the daemon never auto-applies a factory-repo merge closeout on its own initiative") is not fully preserved today; this change closes it.

## 2. Design (candidate b: human-confirm act, 15A §5.2 shape) + (c)'s invariant

**One new event, one new reason, one new verb, one new packet kind, one foreman block. The closeout machinery is reused untouched.**

```mermaid
flowchart TD
  H["human merges factory PR on GitHub"] --> S{"row state at merge time"}
  S -->|"watch/drive state<br/>(PrOpen/ChecksAndReview/AwaitingMerge/<br/>Implementing/Approved)"| O["next observe: head verify<br/>(STALE-HEAD gate unchanged)"]
  S -->|"skipped state<br/>(Escalated/HumanTakeover/<br/>AwaitingAnswer/AwaitingPlanApproval)"| V["factory merge-confirm N<br/>(CLI or bridge button)<br/>records PrMergedConfirmed{actor}"]
  O -->|"no head mismatch"| G{"merge_guard_phase"}
  O -->|"mismatch/absent head"| D["DEFER: loud per-tick warning,<br/>nothing written (unchanged)"]
  G -->|"no guard key + no marker"| P["park Escalated{FactoryMergeGuard}<br/>+ merge_confirm packet (once)"]
  G -->|"EscalationResume OR PrMergedConfirmed<br/>after guard key (or marker, no key)"| C
  V --> A["apply: any non-terminal → AwaitingMerge<br/>(the merge-close lane; poll-only, no claim credit)"]
  A --> O
  P -->|"human: factory escalate resume<br/>OR factory merge-confirm"| G
  C["observe applies merged_closeout<br/>from AwaitingMerge: Merged{sha}<br/>(sha = merge_sha, head-verified)"] --> M["row Merged; factory Merged arms<br/>the fold-forward daemon restart<br/>(finish_drive_outcome, unchanged)"]
```

### 2.1 New event: `TaskEvent::PrMergedConfirmed { actor: String }` (event.rs)

The human "the PR is merged — close the row" act; mirrors `PrOpenConfirmed { actor }` (event.rs:116-126) in shape, family, and funnel discipline. `apply` arm (state.rs, placed with the `PrOpenConfirmed` arm, before the catch-all): **legal from EVERY non-terminal state → `TaskState::AwaitingMerge`**; terminal states refuse via the existing `Terminal` guard (a `Merged`/`Cancelled`/`Rejected` row accepts nothing but the two outcome no-ops — the confirm is refused, anomaly note, nothing written). Bookkeeping fields (`asked_from`/`pre_escalation`/`pre_takeover`) stay untouched — mirrors the `(AwaitingMerge, Merged)` arm; the row is about to go terminal and `verify_projection` stays replay-exact (the arm is deterministic). `event_name` gets its arm (compile-forced).

Why `→ AwaitingMerge` and not a state-neutral marker or direct `→ Merged`:
- `AwaitingMerge` IS the merge-close lane: `plan_for_task` already routes it to `Watch` (poll-only, NOT `launch_eligible` — no claim credit, worker.rs:319-334), the observe arm applies the stale-head gate + guard + closeout unchanged. Zero new walk machinery, zero new `TaskAction`.
- Direct `→ Merged` would certify the merge BEFORE head verification (apply is pure — no IO), stranding a terminal row on a mismatched act; `Merged { sha }` origins stay exactly as today.
- A state-neutral marker would be invisible on the board and would need new walk routing to ever be consumed.

### 2.2 Guard consumes the act: `merge_guard_phase` extension (review.rs:793-809)

`Resumed` (apply the closeout) when EITHER:
- no guard key AND a `PrMergedConfirmed` exists in the replay (the skipped-state shape: the act arrived without a park), OR
- guard key present AND an `EscalationResume` OR `PrMergedConfirmed` has seq AFTER the key (today's resume signal + the new verb on a guard-parked row).

`Fresh`/`Parked` semantics, the park key, the packet gate (append's bool), and the "resume BEFORE the guard is not this merge's decision" rule are unchanged. A marker before the guard key with no later act reads `Parked` (conservative; the shape is daemon-unreachable — the marker flips the phase to `Resumed` before any park can happen).

### 2.3 New escalation reason: `EscalationReason::FactoryMergeGuard` (event.rs)

The guard park (review.rs:619/626) switches from `ReviewerDisagreement` to `FactoryMergeGuard` — serde snake_case `factory_merge_guard`, IDENTICAL to the escalations-row string the guard already writes (review.rs:633), so event reason == escalations reason == act-engine block key == guard dedup prefix. One line each in the guard's packet text (review.rs:628/636: "merge-confirm or resume applies this closeout, abandon leaves the row") and one new recommendation arm in `worker.rs::escalation_summary` (worker.rs:962 — the only exhaustive match; "confirm the merge (`factory merge-confirm {task}` or the packet button) — the daemon verifies the recorded head and closes the row; abandon rejects"). Existing parked rows keep their immutable log history; the new reason applies to new parks. `apply` needs no change for the park (reason is payload; the `Escalated` origins already cover every state the observer reaches).

### 2.4 The drive gate becomes a named, tested predicate (requirement 3c invariant)

Extract `pub(crate) fn drive_licensed(poll: PrPoll) -> bool { matches!(poll, PrPoll::NoPr | PrPoll::Open) }` (worker.rs) and route BOTH drive arms through it (the `PrOpen|ChecksAndReview` arm's reviewer-dispatch gate, worker.rs:2194, and the catch-all's implementation gate, worker.rs:2233). Merged/closed-unmerged polls never license a drive — one source, pinned by test. No walk-level pre-poll: it would cost one GitHub call per open row per tick for a gate that already exists at the drive arm (bounded by the claim cap); see §3.

### 2.5 The human surface: CLI verb + bridge button + packet kind

- **Store funnel** (sqlite.rs): new kind `NOTIFY_MERGE_CONFIRM = "merge_confirm"` (+ title arm at sqlite.rs:3196 shape). The `Escalated` arm of `enqueue_notification` (sqlite.rs:3659-3693) switches kind to `NOTIFY_MERGE_CONFIRM` when `reason == FactoryMergeGuard` (dedup `notify:{task}:merge_confirm:{seq}`, the escalated arm's pattern); packet body carries the PR number (`tasks.pr_number`, already read there) and the three-verb solution line. Other reasons keep `NOTIFY_ESCALATED` byte-identical.
- **Bridge** (embed.rs + bridge.rs): `VERB_MERGE_CONFIRM = "merge_confirm"`, added to `parse_custom_id`'s known verbs (embed.rs:48-51); `buttons_for(NOTIFY_MERGE_CONFIRM)` = [Confirm merge (3), Resume task (3), Abandon task (4)] — one packet, all three human verbs (`apply_verb` matches verbs, not kinds); `color_for` yellow like escalated. `apply_verb` arm mirrors `VERB_OPEN_PR` (bridge.rs:813-841): records `PrMergedConfirmed { actor: "discord:<id>" }` under row-scoped key `merge_confirm:{task}:{row.id}`, `Permission::Escalate` (the open_pr parity class, bridge.rs:482-491), resolve-on-click, anomaly note on a refused transition (terminal row). 14A's "Buttons by kind" line (14A:75) updated.
- **CLI** (main.rs): `Command::MergeConfirm { task: u64 }` → `factory merge-confirm <task>` (clap kebab-case, the `OpenPr`→`open-pr` precedent), dispatch sibling at main.rs:2893. `cmd_merge_confirm` (sibling of `cmd_open_pr`, main.rs:838): pre-checks — terminal row → clean refusal, nothing written; `store.latest_head` `None` → refusal "no recorded PR head — nothing to reconcile", nothing written; else record under `merge_confirm:{task}:{rfc3339}` (the `cmd_open_pr` timestamp-key precedent; bridge clicks dedup per notification row), actor `cli_actor()`; `Transition` error → the `cmd_open_pr` ANOMALY discipline. Success line names the recorded head and that the daemon verifies it on the next observe.
- **`reconciliation_verbs`** (state.rs:74-114): add `merge-confirm` from `Escalated` (unconditional — the marker needs no origin, unlike resume/open-pr; list becomes `[resume?, open-pr?, abandon, merge-confirm, cancel]`) and from `HumanTakeover` (`[resume, merge-confirm, cancel]`) — the two human-parked states where the observer never runs and the merged-PR situation has no other route. NOT from watch/drive states (the guard packet carries the act; the STALE-HEAD defer's verb list must stay actionable — `merge-confirm` does not resolve a head mismatch, it defers again). Matrix test + its consistency check updated accordingly.

### 2.6 Foreman block (owner-gate preservation + no-conflict, requirements 2/5)

`acts.rs`: new constant `MERGE_GUARD_REASON: &str = "factory_merge_guard"` (the `SECURITY_REASON` pattern, acts.rs:104); `episode_gate` (acts.rs:349-381) defers EVERY option of an episode whose newest escalation reason is it, with a pinned reason ("factory merge guard: owner-gated merge closeout — human act only"), audit row included. Global (not resume-only) per the security-gate precedent (acts.rs:51-53 module docs). The `ForemanVerb` vocabulary is unchanged — the foreman can never recommend or record `PrMergedConfirmed`; the act engine cannot auto-apply a factory merge closeout, for this change's parks AND pre-change parks (the block keys on the escalations-row string, already written today). The foreman's `parked` trigger signature (`escalated:factory_merge_guard`, read from the escalations row) is unchanged; diagnosis budget dedups per episode as today.

**No packet storm** (requirement 5): the verb records one event per human act (no periodic source); the guard park's packet gate is unchanged (one packet per park cycle, dedup seq-keyed); `PrMergedConfirmed` appends enqueue NO packet (funnel `_` arm); the closeout's `Merged` appends enqueue none; the foreman defers with one audit row per episode. A merged-but-unreconciled row in a skipped state produces zero new observations (no act, no event, no packet).

## 3. Justification against the alternatives (plan is hash-bound at approval)

- **(a) extend the merge observer to poll `pr_for_branch` for every open row with a recorded PR head**: rejected as the primary mechanism. (i) It adds a per-row GitHub call per tick for every open row (rate-limit/cost; the current design polls only inside claimed drives, bounded by the claim cap). (ii) Routing a `HumanTakeover` row can't "park with a packet" — `(HumanTakeover, Escalated)` is illegal — so it degenerates into a dedicated action that waits for a human act anyway: strictly more machinery than the verb, for the same closeout. (iii) Detection without a human act does not satisfy the owner-gate requirement by itself. Its one real merit (the human learns about the merge) is covered for daemon-detected shapes by the guard-park `merge_confirm` packet; for skipped-state rows the human is the one who merged.
- **(c) walk-level routing before `plan_for_task`**: rejected as the primary mechanism — it stops the doomed Drive but provides no closeout route, and needs (a)'s per-row polling to know the PR is merged. Its invariant ("a merged-PR row never dispatches a doomed Drive") is ALREADY enforced at the drive arm by the catch-all observe-first gate (issue #36, 85bdb7b — predates task 69); this change makes that gate a named predicate consumed by both arms and pins it with a test, which is the durable form of (c) without a second polling layer. The new route adds no drive path: the marker lands in `AwaitingMerge`, a poll-only lane.
- **(b) chosen**: matches the established 15A §5.2 pattern (`PrOpenConfirmed`/`open-pr`: human act recorded through the funnel, daemon consumes), reuses the entire observe→verify→guard→closeout chain, keeps `apply` total and replay-exact, and puts the owner-gate decision exactly where the owner policy puts it: a human act.

## 4. Files to change (exact)

**Protected (declare in the PR body `Protected paths:` marker):**
1. `crates/factory-core/src/event.rs` — `PrMergedConfirmed { actor }` (sibling of `PrOpenConfirmed`); `EscalationReason::FactoryMergeGuard`.
2. `crates/factory-core/src/state.rs` — `apply` arm `(_, PrMergedConfirmed) → AwaitingMerge` (with the `PrOpenConfirmed` arm); `event_name` arm; `reconciliation_verbs` additions; test updates (`reconciliation_verbs_match_the_matrix` + consistency-check arm).
3. `crates/factory-orchestrator/src/review.rs` — guard reason + packet text (619-639); `merge_guard_phase` extension (793-809); guard-reason literals in guard-simulating tests (2457, 2586, 3340).
4. `crates/factory-orchestrator/src/worker.rs` — `drive_licensed` predicate + both arm routes (2194, 2233); `escalation_summary` arm (962).
5. `crates/factory-store/src/sqlite.rs` — `NOTIFY_MERGE_CONFIRM` constant + title arm; funnel kind switch + packet body (3659-3693).
6. `docs/specs/12A-orchestration-recovery.md` — §2 event-table row for `PrMergedConfirmed`; `Escalated` row reason list + `FactoryMergeGuard` line; reconciliation paragraph after the PrClosedUnmerged paragraph (12A:91-99); §10 reason list (12A:254).
7. `docs/specs/13A-self-modification.md` — §5 merge-guard paragraph: new reason, marker consumption, skipped-state route, foreman block, packet kind.
8. `docs/specs/15A-foreman.md` — §3.4 CLI verb list (`factory merge-confirm <task>`); §5.3 never-list (the foreman never records `PrMergedConfirmed` / applies a factory merge closeout; every option defers on a `factory_merge_guard` episode).
9. `docs/specs/14A-discord-bridge.md` — buttons-by-kind line (14A:75).

**Unprotected:**
10. `crates/factory-cli/src/main.rs` — `Command::MergeConfirm`, dispatch, `cmd_merge_confirm` + tests.
11. `crates/factory-discord/src/embed.rs` — `VERB_MERGE_CONFIRM`, `parse_custom_id`, `buttons_for`, `color_for` + tests.
12. `crates/factory-discord/src/bridge.rs` — `apply_verb` arm, permission map + tests.
13. `crates/factory-foreman/src/acts.rs` — `MERGE_GUARD_REASON`, `episode_gate` block + test.
14. `pr-assets/merge-confirm/reconcile-flow.svg` — the §9 visual (hand-authored SVG; the reconcile flow of §2 — the PR-creation gate hard-fails without a pr-assets asset).

No registry change (`config/repos.toml` untouched), no store schema migration (new notification KIND is a value, not a column), no `pr_confirm_pending`/STALE-HEAD/`merged_closeout` behavior change.

## 5. Test strategy (tests are the contract; failing-then-green, in-container `make test`)

New tests (naming pinned for the criterion bindings):
- review.rs `task_69_shape_reconciles_to_merged_through_the_human_act` — factory fixture (`is_factory = true` appended to `TRI_REVIEWER_REGISTRY`, the 3265 pattern); BOTH shapes — `HumanTakeover` (task 69's exact state) and `Escalated{SecurityFinding}`; walk records `PrCreated{79, head}` (sets `pr_number`+head); record `PrMergedConfirmed`; `apply_merge_observation` with `PrState{merged, head_sha == recorded, merge_sha}` → `StepOutcome::Merged`, state `Merged`, replay tail `Merged{merge_sha}`, `latest_head == (79, head)`.
- review.rs `merge_confirm_with_a_stale_head_defers_without_events` — marker + mismatched merged head → `Waiting` + `PrPoll::Merged`, row stays `AwaitingMerge`, NO `Merged`/`Escalated` event, warning names both heads + `DEFERRED` (the 2977 pattern).
- review.rs `factory_repo_never_applies_the_closeout_without_the_human_act` — factory fixture, no marker, merged + verified → guard parks `Escalated{FactoryMergeGuard}` under the guard key, NO `Merged` event (the owner-gate refusal).
- review.rs `merge_guard_phase_reads_replay_exactly` — extend: marker-without-key → `Resumed`; marker after key → `Resumed`; marker before key, no act after → `Parked`.
- worker.rs `merged_or_closed_polls_never_license_the_drive` — `drive_licensed`: `NoPr|Open` → true; `Merged|ClosedUnmerged` → false.
- worker.rs — `escalation_summary` pin: `FactoryMergeGuard` recommendation names `merge-confirm`.
- sqlite.rs `factory_merge_guard_park_enqueues_the_merge_confirm_packet` — kind switch + one-packet dedup; a different reason still enqueues `escalated` (unchanged).
- main.rs `merge_confirm_parses_and_records_the_human_act` — parse, record `PrMergedConfirmed{actor cli:…}`, terminal refusal writes nothing, no-head refusal writes nothing (the 3654 open_pr pattern).
- embed.rs — `merge_confirm` custom_id round-trip + `buttons_for` three-button pin.
- bridge.rs `merge_confirm_button_records_the_human_act` — click records under `merge_confirm:{id}:{row.id}`, unauthorized actor refused, replay dedups, terminal-row click → anomaly note (the 1996/2084 open_pr patterns).
- acts.rs `acts_defer_on_a_factory_merge_guard_reason` — every option defers with the pinned reason + one audit row (the 1212 security pattern).
- state.rs `pr_merged_confirmed_moves_every_non_terminal_state_to_awaiting_merge` — all 11 non-terminal projections → `AwaitingMerge`; the 3 terminal → `TransitionError::Terminal`.

Unchanged pins that must stay green (the non-regression contract): `a_merged_pr_closes_the_row_from_every_state_with_a_pr` (2263), `closeout_from_implementing_with_real_pr_created_closes_the_row` (3308 — "the closeout lands for ANY repo", non-factory auto-closeout with NO marker), `stale_head_at_merge_defers_the_closeout` (2977), `factory_repo_with_a_stale_head_defers_without_parking` (3258), `guard_park_resume_closeout_through_the_store` (2485, reason literal updated), `pr_confirm_pending` tests (flow.rs:5686+), `defer_message_suggests_only_the_states_legal_verbs` (3418).

## 6. Verification

- All gates in-container on a DEDICATED target volume (the shared `factory-cargo-target` stale-rlib false-red hazard, task-44/48/69 notes): `make fmt`, `make clippy`, `make test TARGET_VOL=factory-cargo-target-merge-confirm` (task-69 used the same pattern with `…-final`; the Makefile's `-u $(id -u):$(id -g)` keeps ownership host-side).
- `python3 scripts/check_pr_policy.py` semantics: the PR body carries `Protected paths:` + the four protected globs the diff touches (orchestrator owns the PR body; declared here in `protected_path_decls`).
- Post-merge operator runbook (NOT part of this change — requirement 6): with the daemon folded forward, `factory merge-confirm 69` moves the `HumanTakeover` row into the merge lane; the next observe head-verifies (3c5c7ae == merged head), the guard reads the marker, `merged_closeout` lands `Merged{cdc96b8}`, and the factory `Merged` outcome arms the fold-forward restart (`finish_drive_outcome`, worker.rs:2303-2314).

## 7. Assumptions (the approval gate reviews these)

1. **Guard reason change** `ReviewerDisagreement` → `FactoryMergeGuard` is in scope: it makes the park self-describing (packet, status, 13A) and unifies event reason == escalations reason == act-engine block key == `factory_merge_guard`. Pre-change parked rows keep their log (immutable) and are still blocked (the block reads the escalations-row string written since M4-r2).
2. **The verb is repo-uniform** (no registry gate): on non-factory repos it is a harmless no-op-ish act (the auto-closeout already applies there); requirement 2's "non-factory unchanged" pins the AUTO path, which this change does not touch.
3. **Marker bookkeeping fields untouched** (mirrors the `(AwaitingMerge, Merged)` arm); replay-exactness holds because the arm is deterministic.
4. **CLI re-invocation appends a fresh marker** (timestamp dedup, the `open-pr` precedent) — a harmless `AwaitingMerge` self-transition; bridge clicks dedup per notification row.
5. **The doomed-Drive side effect is already gated** (catch-all observe-first, issue #36): this change names + tests the gate rather than adding a walk pre-poll; the acceptance criterion is satisfied by the predicate pin plus the existing observer-level pins.
6. **A premature confirm** (PR still open when the human acts) parks nothing: the open-PR observe path is unchanged (`Waiting`/`Open`); the row sits `AwaitingMerge` until the PR merges (self-heals) or closes (the closed-PR park takes over). The CLI pre-check refuses only headless/terminal rows — it never polls GitHub (the daemon does the IO, the `open-pr` precedent).

## 8. Out of scope

- Mutating the task-69 row (requirement 6 — operator act post-merge).
- Stale-head recovery redesign (the defer stays loud-and-terminal-agnostic; mismatched merged PRs remain a human `takeover`/`cancel` decision — unchanged discipline).
- `pr_image_asset` diff-aware pick (task-69 follow-up candidate 1 — known, separate).
- The broader foreman/reviewer-disagreement autonomy question (15A §5.3 says reviewer disagreements never enter an autonomous path; the act engine blocks only security today — this change blocks the merge-guard reason only; a fleet-wide tightening is a separate owner decision).
- Walk-level per-row PR polling (rejected, §3).

## Scope

- `crates/factory-core/**`
- `crates/factory-orchestrator/**`
- `crates/factory-store/**`
- `crates/factory-cli/**`
- `crates/factory-discord/**`
- `crates/factory-foreman/**`
- `docs/specs/**`
- `pr-assets/merge-confirm/**`

## Protected paths declared

- `crates/factory-core/**`
- `crates/factory-orchestrator/**`
- `crates/factory-store/**`
- `docs/specs/**`

## Acceptance criteria

- A factory row in a non-watch state (HumanTakeover or Escalated) whose PR is merged on GitHub with the recorded head matching the merged head reaches Merged after the human act PrMergedConfirmed is recorded and the next merge observation runs — pinned by a failing-then-green test in `make test` (review.rs task_69_shape_reconciles_to_merged_through_the_human_act).
- A merge-confirm whose recorded head mismatches (or is absent versus) the merged PR's head writes no events, leaves the row where it is, and prints the loud STALE-HEAD deferral warning naming both heads — pinned by a test (review.rs merge_confirm_with_a_stale_head_defers_without_events).
- A factory-repo merged PR with no recorded human act is never auto-closed: the merge guard parks the row Escalated{FactoryMergeGuard} and writes no Merged event — pinned by a test (review.rs factory_repo_never_applies_the_closeout_without_the_human_act); and the foreman act engine defers every option on a factory_merge_guard episode — pinned by a test (acts.rs acts_defer_on_a_factory_merge_guard_reason).
- Non-factory repos keep today's auto-closeout: a merged, head-verified PR closes a watch-state row with no human act — the existing pin test (closeout_from_implementing_with_real_pr_created_closes_the_row, 'the closeout lands for ANY repo') stays unchanged and green.
- The implementation drive is licensed only by PrPoll::NoPr | PrPoll::Open through one named predicate (drive_licensed) that both drive arms consult — a merged or closed-unmerged poll never licenses Drive — pinned by a test (worker.rs merged_or_closed_polls_never_license_the_drive).
- The new verb surface exists and is tested: CLI `factory merge-confirm <task>` (records PrMergedConfirmed; refuses terminal rows and rows with no recorded head, writing nothing) and a Discord bridge button on the merge_confirm packet gated on the Escalate permission.
- Docs updated in the same change: 12A §2 (event-table row for PrMergedConfirmed, FactoryMergeGuard in the Escalated row, reconciliation paragraph, §10 reason list), 13A §5 merge-guard section, 15A §3.4 verb list + §5.3 never-list, 14A buttons-by-kind line.
- The PR carries the §9 visual under pr-assets/merge-confirm/ and its body carries the `Protected paths:` marker declaring exactly the protected globs the diff touches.
- Gates green in-container on a dedicated target volume: make fmt, make clippy, make test (shared-volume stale-rlib false-reds avoided).

## Criterion checks

- A factory row in a non-watch state (HumanTakeover or Escalated) whose PR is merged on GitHub with the recorded head matching the merged head reaches Merged after the human act PrMergedConfirmed is recorded and the next merge observation runs — pinned by a failing-then-green test in `make test` (review.rs task_69_shape_reconciles_to_merged_through_the_human_act).
  check: grep -q "task_69_shape_reconciles_to_merged_through_the_human_act" crates/factory-orchestrator/src/review.rs && grep -q "PrMergedConfirmed" crates/factory-core/src/state.rs && grep -q "PrMergedConfirmed" crates/factory-core/src/event.rs
- A merge-confirm whose recorded head mismatches (or is absent versus) the merged PR's head writes no events, leaves the row where it is, and prints the loud STALE-HEAD deferral warning naming both heads — pinned by a test (review.rs merge_confirm_with_a_stale_head_defers_without_events).
  check: grep -q "merge_confirm_with_a_stale_head_defers_without_events" crates/factory-orchestrator/src/review.rs
- A factory-repo merged PR with no recorded human act is never auto-closed: the merge guard parks the row Escalated{FactoryMergeGuard} and writes no Merged event — pinned by a test (review.rs factory_repo_never_applies_the_closeout_without_the_human_act); and the foreman act engine defers every option on a factory_merge_guard episode — pinned by a test (acts.rs acts_defer_on_a_factory_merge_guard_reason).
  check: grep -q "factory_repo_never_applies_the_closeout_without_the_human_act" crates/factory-orchestrator/src/review.rs && grep -q "FactoryMergeGuard" crates/factory-core/src/event.rs && grep -q "factory_merge_guard" crates/factory-foreman/src/acts.rs && grep -q "acts_defer_on_a_factory_merge_guard_reason" crates/factory-foreman/src/acts.rs
- Non-factory repos keep today's auto-closeout: a merged, head-verified PR closes a watch-state row with no human act — the existing pin test (closeout_from_implementing_with_real_pr_created_closes_the_row, 'the closeout lands for ANY repo') stays unchanged and green.
  check: grep -q "the closeout lands for ANY repo" crates/factory-orchestrator/src/review.rs
- The implementation drive is licensed only by PrPoll::NoPr | PrPoll::Open through one named predicate (drive_licensed) that both drive arms consult — a merged or closed-unmerged poll never licenses Drive — pinned by a test (worker.rs merged_or_closed_polls_never_license_the_drive).
  check: grep -q "fn drive_licensed" crates/factory-orchestrator/src/worker.rs && grep -q "merged_or_closed_polls_never_license_the_drive" crates/factory-orchestrator/src/worker.rs
- The new verb surface exists and is tested: CLI `factory merge-confirm <task>` (records PrMergedConfirmed; refuses terminal rows and rows with no recorded head, writing nothing) and a Discord bridge button on the merge_confirm packet gated on the Escalate permission.
  check: grep -q "MergeConfirm" crates/factory-cli/src/main.rs && grep -q "cmd_merge_confirm" crates/factory-cli/src/main.rs && grep -q "VERB_MERGE_CONFIRM" crates/factory-discord/src/embed.rs && grep -q "merge_confirm_button_records_the_human_act" crates/factory-discord/src/bridge.rs
- Docs updated in the same change: 12A §2 (event-table row for PrMergedConfirmed, FactoryMergeGuard in the Escalated row, reconciliation paragraph, §10 reason list), 13A §5 merge-guard section, 15A §3.4 verb list + §5.3 never-list, 14A buttons-by-kind line.
  check: grep -q "PrMergedConfirmed" docs/specs/12A-orchestration-recovery.md && grep -q "FactoryMergeGuard" docs/specs/12A-orchestration-recovery.md && grep -q "FactoryMergeGuard" docs/specs/13A-self-modification.md && grep -q "merge-confirm" docs/specs/15A-foreman.md && grep -q "merge_confirm" docs/specs/14A-discord-bridge.md
- The PR carries the §9 visual under pr-assets/merge-confirm/ and its body carries the `Protected paths:` marker declaring exactly the protected globs the diff touches.
  check: test -f pr-assets/merge-confirm/reconcile-flow.svg

