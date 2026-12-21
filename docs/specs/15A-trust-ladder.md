# 15A — Trust Ladder

A graduated-authority design for proven-mechanical Tier-1 work: what evidence
earns a narrow task class auto-approval or auto-merge, what revokes it
instantly, and which parts stay human forever. The rules ship as **tested
predicates, not prose alone** — the gap report's own critique of this repo
("criteria→evidence binding is LLM-judged prose",
`research/software-factory-talk-gap-report-2026-12-14.md`, verdict-table
"Partially, mechanically strong / semantically weak" row) is the reason every
gate, revocation trigger, and lapse below has a named test in
`crates/factory-core/src/trust.rs`.

Companion documents: `docs/specs/8A-verification-contracts.md` (review rounds,
merge-readiness, drift, acks, tiers), `docs/specs/11A-execution-security.md`
(what is mechanically enforced at launch), `docs/specs/12A-orchestration-recovery.md`
(event vocabulary, recovery). Enforcement code for anything in this document:
**none — inert by construction** (§0).

## 0. Status: PROPOSAL — unenforced

Nothing in the daemon reads this document. No `TaskEvent` or `TaskState`
variant exists for trust; no `config/repos.toml` key exists for it; no CLI
surface exists for it. What ships is:

1. this spec — the design, the rules, and the falsification criteria;
2. `crates/factory-core/src/trust.rs` — the rules as pure, IO-free,
   async-free predicates (`TrustClass` validity, `Evidence`/`Thresholds`,
   `graduation_ready`, `revoked_now`, `TrustAuthority`), with zero callers
   outside its own tests.

Activation is a future decision (§10), and the event enum is S5 identity
(`plans/cybernetic-factory-management.md` §3, S5 row: "new states/paths/tiers
are S5 decisions, not tuning") — wiring trust into the flow is an event-enum
and state-machine change that goes through the event enum like everything
else, never a side channel (AGENTS.md non-negotiable 2). The module is the
falsification harness in code: activation later becomes wiring, not redesign.

## 1. Problem and scope

The gap report's P3.9 (`research/software-factory-talk-gap-report-2026-12-14.md`,
Trilium `research/`, lines 153–156): **no trust ladder.** A human approves
every plan and performs every merge (`README.md:3-4`, `:16` — "with a human at
every decision that matters", "humans approve plans and merge PRs";
`docs/specs/8A` §3 — "`ready()` only ever says 'safe to present for merge' —
the human always performs the merge"; `docs/specs/12A` §2 — "The daemon never
merges; a human merges, on every repo") with no graduation path for
proven-mechanical Tier-1 work. The report marks this deliberate and
defensible at personal scale; it is the hard ceiling on the talk's
"autonomous over long horizons" claim.

The repo's own plans already name the lever. `plans/cybernetic-factory-management.md`
§5 (lines 218–221): "Human-minutes-per-PR (already computed) is also the
sensor for *the human being managed by their own dashboard* — if approval
minutes dominate the human budget, **raise tier thresholds (let lower-variety
tasks self-approve under policy) rather than approving faster**." The prior
art for the invariants is `docs/factory-audit.md` C-H4 (Blog theme B8/B15):
risk-tiered approval **set by the change, not the author**; always-human
paths; **bot approval never counts as human**; approval scoped to one commit.
The cybernetic plan §2 adds the constraint that shapes the whole design:
**every new counteraction is itself a disturbance** (lines 121–124) — an
auto-approval path needs its own bound, sensor, and escalation path at
introduction, or it becomes the next unmodeled failure sequence.

Scope of the ladder:

- **In:** graduated *authority* for registry-declared narrow task classes —
  who may record a plan approval (`L1`), and whether the factory may act on
  `merge_ready` (`L2`), earned per class from evidence the store already
  holds.
- **Out:** anything that changes what verification decides. `merge_ready`
  (8A §3), scope drift (8A §4), the security gate (8A §5), and the tier rules
  (8A §6) are untouched: the ladder sits *around* them, never inside them.
  Task-level anomalies always park to the human exactly as today — aggregate
  evidence changes *authority*, never the fate of an individual task (§8).

## 2. Vocabulary

- **Class** — a registry-declared narrow task shape:
  `{ name, globs, max_files, max_lines }` (§3). Membership is a function of
  the change's shape, nothing about who or what wrote it (C-H4: "set by the
  change, not the author").
- **Rung** — an authority level for a class: `L0` (human approves, human
  merges — the default), `L1` (earned auto-approval, human merges),
  `L2` (earned auto-approval + factory merge execution). There is no `L3`.
- **Evidence window** — the trailing span of per-class counters a
  graduation reads (§4). A window starts at the class's first task and is
  **fresh after any revocation**: re-graduation counts only evidence recorded
  after the revocation (§6, no snap-back).
- **Evidence hash** — sha256 hex over the evidence snapshot a graduation was
  computed from; the same hash discipline as plan approval
  (`crates/factory-core/src/plan.rs:12-15`). The actor string carries it, so
  an approval names the exact evidence that earned it.
- **Actor strings** — human-side actions carry `factory_store::actor_id()`
  (`crates/factory-store/src/lib.rs:51-70`: `uid:<n>` from loginuid, else
  sanitized `$USER`, else `operator`). A trust approval carries
  `trust:<class>@<evidence-hash>` — a structurally non-human actor (§7, §8).

## 3. Task classes

A class is a registry-declared entry — `config/repos.toml` is protected in
every registry entry, so editing the class table is a human commit, never a
task:

```toml
# Illustrative — NO such key ships (see §11: a knob with no reader violates
# the drift_warn_threshold precedent, config/repos.toml:56-64).
[[repos.trust_classes]]
name = "repo-docs"
globs = ["docs/onboarding/**"]
max_files = 5
max_lines = 400
tier = "Tier1"
```

Hard validity rules, enforced at registry load — strict-parse culture: an
invalid class is a **load failure**, never a silently ignored knob.

1. **Tier-1 only.** A class whose declared `tier` is not `Tier1` is invalid.
   The gap is explicitly about "proven-mechanical Tier-1 work"; Tier-2/3 work
   is always-human by rule (§7 item 6). Test: `tier_two_or_above_class_is_invalid`.
2. **Class globs ∩ protected_paths = ∅.** A class may never include a
   protected path; intersection ⇒ load failure. Tests:
   `class_intersecting_protected_paths_is_invalid`.
3. **Glob shape is decidable.** A class glob must be an exact path (no `*`)
   or a `<prefix>/**` prefix form — the two shapes `protected_paths` actually
   takes in every registry entry. Any other shape (`*` within a segment,
   mid-pattern `**`, bare `*`) is a load failure. The disjointness decision
   reuses `plan::scope_drift`'s matching semantics (`crates/factory-core/src/plan.rs:47-70`,
   no new predicate language) in both directions: a class is invalid iff any
   class glob and any protected glob overlap, decided by
   `scope_drift(&[protected], &[class_glob])` or `scope_drift(&[class_glob],
   &[protected])` coming back empty (one covers the other). Over the
   exact/prefix shapes this is the complete test; over general shapes it is
   not, and a shape whose disjointness cannot be proven is a load failure —
   fail-closed, never an accepted knob. Test: `unprovable_glob_shape_is_invalid`.
4. **Non-empty name and non-empty globs.** A class matching nothing is not a
   class. Test: `unprovable_glob_shape_is_invalid` (same test module, empty
   inputs asserted).

**Membership** is evaluated at plan-approval time against the plan's declared
`scope_paths` + shape limits, and post-hoc against the actual
`git diff --name-only base...head` — the same `plan::scope_drift` machinery,
class globs as the scope: a task is a class member iff every touched path is
inside the class globs and the change is within `max_files`/`max_lines`
(`class_membership_and_shape_limits`). No new predicate language ships.

## 4. Rung A — earned plan auto-approval (L0 → L1)

For a named class, the flow records `PlanApproved { plan_version_id, actor:
"trust:<class>@<evidence-hash>" }` (the event already exists, 12A §2 — no new
vocabulary) instead of parking the task in `AwaitingPlanApproval` for a
human. **Human `factory approve` stays legal on any task at any time** —
auto-approval never removes the human's button, only adds a machine path.

### Evidence (every gate, all of them)

Per class, over the trailing window — **≥20 merged class tasks AND ≥90 days
since the class's first task, whichever is later** (sample-size honesty: the
factory runs ~1–3 PRs/week total, so no class graduates for months; that is
the point):

1. **Outcome**: zero `OutcomeRegression` on any class merge within its watch
   window (`docs/specs/8A` §2: outcome labels are "the label source, never
   the merge itself"; the window is the repo's `outcome_watch_days`, default
   7 — `crates/factory-core/src/repo.rs:227` — extended to 14 days for
   graduated classes). Test: `graduation_requires_zero_regressions`.
2. **Drift**: zero `ScopeDriftDetected` on class tasks, **lifetime** — drift
   on a class task means the class predicate lied
   (`Store::drift_stats`, 8A §4). Test: `graduation_requires_zero_drift`.
3. **Flakes**: zero same-SHA CI red→green on class PRs — the `CiCompleted {
   head_sha, green }` pairs already in the event log (12A §2); a red→green
   flip on one SHA is the flake signal. Test:
   `graduation_requires_zero_flakes`.
4. **Spot audits**: zero blocking findings on audits drawn from the class;
   **≥3 audits must have sampled the class before L2** (§5). The audits are
   the existing randomized, out-of-round S3* channel (`spot_audit_pass`,
   `crates/factory-orchestrator/src/review.rs:1458`, every
   `spot_audit_every` merged tasks — default 10, `repo.rs:246`); randomization
   is what keeps sampling honest — the randomized path can't be aimed. Tests:
   `graduation_requires_clean_audits`, `rung_b_requires_three_audit_draws`.
5. **HumanQuestion rate ≤ 10% of class tasks** — a class that constantly
   needs human answers is not mechanical. Measured from findings rows of
   class `FindingClass::HumanQuestion` (8A §2). Test:
   `graduation_requires_low_human_question_rate`.
6. **Overhead**: class verification-overhead ratio within the repo ceiling
   (default 3.0 — `DEFAULT_VERIFICATION_OVERHEAD_RATIO_MAX`, `repo.rs:233`;
   A8). The ladder must not save human minutes by burning tokens. A class
   with **no overhead reading fails the gate** — absence is never permission.
   Tests: `graduation_requires_overhead_within_ceiling`,
   `overhead_reading_absent_fails_closed`.

Plus the window itself: 19 merged tasks or 89 days is not ready —
`graduation_requires_window_honesty`; and every gate is individually
necessary: one dirty counter anywhere ⇒ not ready —
`graduation_requires_every_gate`.

Every signal above **already exists in the store**; the ladder collects
nothing new (§9 F-rows and `trust.rs` `Evidence` name each source).

### Enforcement point and override

The only enforcement point is plan approval: with rung A standing, the flow
writes the trust actor on `PlanApproved`; without it, the task parks exactly
as today. A human `factory approve` (or `PlanRejected`/`ChangesRequested`) on
any task overrides a standing rung A unconditionally — the machine path adds
a record, it never pre-empts the human. Drift revocation is unchanged:
implementation outside the approved plan still revokes the binding and forces
re-plan (8A §4), trust actor or not.

## 5. Rung B — earned merge execution (L1 → L2)

Strictly downstream of L1; never granted without it. The factory acts on
`merge_ready` for class tasks instead of parking in `AwaitingMerge`. Rung B
additionally requires, over all of rung A still clean:

1. **≥90 days at L1 with zero revocations** (`revoked_now` never fired while
   standing).
2. **≥3 spot audits sampled the class** (§4 gate 4) — the audit channel has
   actually looked at class work before it starts merging itself.
3. **A human branch-protection act.** 8A §3 / 11A §1 make agent tokens
   structurally unable to merge (no container holds a GitHub credential, 11A
   §5; the daemon pushes only `factory/task-*` behind a namespace guard). L2
   activation therefore requires the operator to change the repo's GitHub
   rulesets **out-of-band** — a human-only, recorded act; the factory can
   never request or apply it (§10 step 8).

### The L2 safety story is detection-without-response

Outcome regressions are **detected** (`OutcomeRegression`, the only event
legal from a terminal state — a no-op self-transition from `Merged`, 12A §2);
the **human reverts**. No actuator reopens a `Merged` row
(`plans/M6CloseOut.md` C2: "no actuator reopens a Merged row" — the live
status quo after M6). L2 activates **only if the operator accepts that**, in
writing (§10 step 7); otherwise it stays "designed, not activated" — recorded
as a permanent state, not a gap (F6). Tests:
`rung_b_requires_ninety_days_at_l1_clean_and_human_act`.

## 6. Revocation, lapse, and rules-changed

Any **single** trigger drops the class to L0. Revocation is **class-level and
mechanical**; task-level anomalies always park to the human exactly as today
— the S3* invariant of §8, honored explicitly. After any revocation,
re-graduation requires a **fresh full evidence window** — no snap-back: the
window restarts at the revocation, and only merges recorded after it count
toward ≥20/≥90d again.

| # | Trigger | Effect | Test (`trust.rs`) |
| --- | --- | --- | --- |
| R1 | Any 8A §5 security trigger on a class task (secret, new install-script dep, new egress, auth/crypto, protected path, blocking/security finding) | class → L0; the task escalates through the existing path regardless | `revokes_on_security_trigger` |
| R2 | `OutcomeRegression` within the (extended) window on a class task | class → L0 | `revokes_on_outcome_regression` |
| R3 | `ScopeDriftDetected` on a class task | class → L0 | `revokes_on_scope_drift` |
| R4 | Blocking finding from a spot audit of a class merge | class → L0 | `revokes_on_audit_blocking_finding` |
| R5 | Same-SHA CI flake on a class task — the class's CI signal is not trustworthy | class → L0 | `revokes_on_ci_flake` |
| R6 | `HumanTakeover` / `HumanRejection` escalation on a class task, or any explicit human revocation (future `factory trust revoke`; registry edit of the class table) | class → L0 | `revokes_on_human_takeover`, `revokes_on_human_rejection`, `revokes_on_explicit_revocation` |
| R7 | Reviewer tier-raise on a class task — the class was wrong about this task | class → L0 | `revokes_on_reviewer_tier_raise` |
| R8 | **Rules changed**: any edit to the class table, `protected_paths`, tier rules, or thresholds | **all** classes → L0 — evidence predates the rules | `rules_change_resets_all_authority` |
| R9 | **Staleness lapse**: no class merges within 60 days | authority lapses — "absence is never permission"; a ladder that decays without evidence is safe by default | `lapses_on_staleness` |

R8 is not evidence-based and cannot be: it is the `TrustAuthority` reset
(`trust.rs::reset_after_rules_change`) — every standing authority maps to
L0/L0 regardless of how high it stood. R9 fails closed on a missing reading
too: a standing class with no `last_merge_at` has lapsed.

## 7. Always-human, forever (rule-based, not evidence-based)

No amount of evidence moves any of these — the list is closed:

1. **Protected-path changes** — forced Tier3, existing 8A §4/§5 machinery
   unchanged.
2. **Security escalations + Tier-3 acknowledgments** — 8A §5 ack rows stay
   human-written; "shown" ≠ "seen".
3. **The ladder itself** — class table, thresholds, activation, revocation,
   re-enabling after revocation.
4. **S5 identity changes** — event enum, state machine, tier definitions
   (cybernetic §3: "new states/paths/tiers are S5 decisions", not tuning).
5. **New-repo onboarding** — a human writes the registry entry.
6. **Tier-2/3 work** — the ladder is Tier-1-only by rule (§3).
7. **Task origination** — prompts stay human-written; the front door is
   untouched (gap #4 is a separate problem).
8. **Deploy authority** — the ladder never grants it; deploys are
   registry-owned (`factory deploy`), a separate mechanism.
9. **Branch-protection changes** — the L2 prerequisite: a human act on
   GitHub, out-of-band, recorded (§10).

C-H4 invariants, carried verbatim:

- **Bot approval never counts as human.** The `trust:<class>@<evidence-hash>`
  actor is structurally non-human and can never satisfy a human-actor
  predicate — `trust.rs::actor_is_human` rejects trust actors *before* any
  comparison, so even a pathological configured-human equal to the trust
  string does not make it human. Notably 8A §6 tier-lowering ("only a human
  may lower it") stays human-only and unreachable through the ladder. Test:
  `trust_actor_is_structurally_non_human`.
- **Approval scoped to one plan hash** — drift revocation (8A §4) is
  unchanged; a trust approval binds to `(plan_version_id, hash)` exactly like
  a human one.
- **Set by the change, not the author** — class membership is a function of
  the diff's shape (§3); nothing about who or what wrote the task enters any
  predicate.

## 8. Invariants the ladder must never break

1. **S3\* — aggregate evidence changes authority, never the fate of an
   individual task.** A board-level number must not park a task that did
   nothing wrong (8A §4, lines 131–133). Revocation (§6) moves the class's
   *authority*; every in-flight task keeps the fate its own events give it —
   a class dropping to L0 mid-task re-parks the next approval for a human,
   it never retroactively fails a merged PR or re-opens a task.
2. **Human-actor predicates stay human-only** — tier-lowering (8A §6),
   security acks (8A §5), `PlanRejected`, merges on non-L2 repos: no trust
   actor ever satisfies them (§7).
3. **Hash-scoped approval** — the trust approval binds to one plan hash;
   drift still revokes it (8A §4).
4. **No actuator reopens a `Merged` row** (M6CloseOut C2; 12A §2:
   `OutcomeRegression` is the only event legal from a terminal state, a no-op
   self-transition). L2's detection-without-response caveat (§5) exists
   because this invariant is not negotiable from inside the ladder.
5. **The event enum is S5 identity** — the ladder adds no event, no state,
   no transition (§11). Wiring it later goes through the event enum like
   everything else (AGENTS.md non-negotiable 2).

## 9. Falsification criteria

What kills the ladder even if the evidence says "graduate". Each row: an
observable trigger and a measurement source drawn from data the store already
holds. The quarterly regulator review (`docs/ops-quarterly.md`) is where
these are read.

| # | Criterion | Observable trigger | Measurement source (existing) | Action when it fires |
| --- | --- | --- | --- | --- |
| F1 | **Signal absence** | After two quarters of graduated classes, post-graduation regression/drift rates are indistinguishable from matched non-graduated Tier-1 tasks ⇒ the evidence carries no signal | `task_events` `OutcomeRegression` + `ScopeDriftDetected` counts, split by class membership (membership derivable: `plan_versions.scope_paths` + diff paths vs class globs, §3) | Freeze all classes at L0 |
| F2 | **Audit blindness** | A `docs/drills.md`-style drill injecting a known-bad merged change into a scratch store is **not** flagged by the spot-audit path ⇒ audits are decorative (S3*: "make it informational, not punitive, or the channel lies") | Scratch-store audit verdict rows from `spot_audit_pass` (`review.rs:1458`) | Audits come out of the graduation requirements (gate 4) |
| F3 | **Human-minutes inversion** | Human-minutes-per-PR rises post-activation vs baseline ⇒ the ladder manages the human, not the agents | The cybernetic §5 sensor — human-minutes-per-PR, already computed (`plans/cybernetic-factory-management.md:218-221`) | Suspend |
| F4 | **Label-effect gaming** | Laya quality scores on class tasks trend down vs non-class, or planner scope-shaping concentrates work into classes ⇒ the ladder selects for thin plans (ops-quarterly names this label effect) | `factory export laya` dataset (12A §2) + `plan_versions.scope_paths` class-membership rate over time | Freeze |
| F5 | **Whiplash** | A class revoked and re-graduated twice within one window ⇒ thresholds fit noise | Revocation-trigger events per class per window (same `task_events` split as F1) + the §10 decisions-log records | Freeze the class at L0 |
| F6 | **Detection-without-response** | The operator refuses the L2 caveat at activation ⇒ L2 stays designed-not-activated permanently | The §10 activation record (plans/ decisions log); the no-reopen property is event-vocabulary fact (12A §2), not a measurement | Record "designed, not activated" — a permanent state, not a gap |
| F7 | **Prematurity meta-criterion** | After 12 months no class is within reach of the evidence windows (factory too small — ~1–3 PRs/week total) | Per-class `Evidence` counters (`merged_tasks`, `first_task_at`) from store task events; "within reach" = ≥50% of the way to both windows (10 tasks ∧ 45 days) | Record the gap report's own reading — human approval is right at personal scale — so it does not rot into cargo cult |

## 10. Activation procedure (when/if the owner decides)

Per class, all human steps, recorded in the plans/ decisions log (the repo's
existing record surface — `docs/ops-quarterly.md` names it):

1. **Snapshot the evidence** for the class: the §4 gates, computed from
   store queries only (task_events, plan_versions, findings rows, audit rows,
   agent_runs usage — every source named in §4/§9 exists today).
2. **Check every gate** against the thresholds (first values: 20 tasks / 90
   days / 0 regressions / 0 drifts / 0 flakes / 0 audit failures / ≤10%
   HumanQuestion / overhead ≤ 3.0 — tuning targets for the quarterly review,
   not frozen constants). Compute the **evidence hash** (sha256 over the
   snapshot, `plan.rs:12-15` discipline).
3. **Write the class entry** into `config/repos.toml` — a human commit; the
   §3 validity rules apply at load (invalid class ⇒ load failure).
4. **Record the activation** in the decisions log: class name, evidence
   hash, date, operator.
5. **Drill the audit channel** (F2, `docs/drills.md` dormant-control
   discipline): inject a known-bad merged change into a scratch store and
   verify the spot-audit path flags it — before the class goes live, and at
   every quarterly drill afterwards.
6. **Quarterly** (`docs/ops-quarterly.md`): the regulator review reads ladder
   status and walks F1–F7.

Rung B additionally:

7. **Accept the caveat in writing** (decisions log): detection-without-response —
   regressions are detected, the human reverts, no actuator reopens a `Merged`
   row (§5). Refusal ⇒ L2 stays designed-not-activated permanently (F6).
8. **Change the GitHub rulesets out-of-band** — the human branch-protection
   act; the factory never requests or applies it (§5).
9. **Record the ruleset change** (date, ruleset, operator) beside the
   activation record.

Revocation needs no procedure — it is mechanical (§6). The revocation and its
evidence are recorded in the decisions log; re-graduation then requires a
fresh full window.

## 11. Non-goals

- **No new events, states, or transitions** — the event enum is S5 identity
  (§8.5); activation is a future decision that goes through the event enum.
- **No registry keys in this change** — a knob with no reader violates the
  repo's own `drift_warn_threshold` precedent (the knob sits where the human
  reads it, `config/repos.toml:56-64`); the class table ships when (if) a
  reader exists.
- **No CLI surface** — no `factory trust` subcommand ships; §10's steps are
  store queries a human runs.
- **No actuator** — nothing in the daemon reads `trust.rs`; the module is
  inert (§0).
- No model routing, no triage front door (gaps 1/4 — separate problems).
- No change to `merge_ready`, drift machinery, tier rules, or the event enum.
- No multi-operator/per-person permissions — single-operator assumption
  (gap 12): the ladder is per task-class, not per-person.
- README untouched: its "humans approve plans and merge PRs" stays true
  until (if) a class activates; the layout-table addition is deferred to the
  activation PR.

```mermaid
stateDiagram-v2
    L0: L0 human-approve + human-merge (default)
    L1: L1 auto-approve, human merges
    L2: L2 auto-approve + auto-merge
    [*] --> L0
    L0 --> L1: rung A evidence (≥20 tasks ∧ ≥90d, all gates clean)
    L1 --> L2: rung B (≥90d at L1, clean, ≥3 audit draws) + human branch-protection act
    L1 --> L0: any single trigger / staleness / rules-changed
    L2 --> L0: any single trigger / staleness / rules-changed
    L0 --> L0: re-graduation needs a fresh full window
```