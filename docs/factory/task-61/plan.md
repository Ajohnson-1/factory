<!-- factory task 61 · plan-hash b7509d3ea1974fc4fcbecdebdcb6d071c77aae4e3926572e5084016155bc0d7a · tier Tier3 -->

# Design the trust ladder: graduated approval spec and inert predicates

## Plan

# Trust ladder — design-first close of gap P3.9

## Context

Gap report P3.9 (`research/software-factory-talk-gap-report-2026-12-14.md:153-156`): human approves every plan and performs every merge (`README.md:3-4`, 8A §3 — "the human always performs the merge", 12A §2 — "The daemon never merges, a human merges, on every repo") with no graduation path for proven-mechanical Tier-1 work. The report itself marks this deliberate and defensible at personal scale; the task is a safety-first design that earns (or refuses) graduation, not a default-on autonomy feature.

What I read before planning: the gap report (P3.9 + verdict table line 55), README, 8A (§3 merge predicate, §4 drift, §5 ack, §6 tiers), 11A §3 (branch protection makes agent tokens physically unable to merge), 12A §2 (event vocabulary; `OutcomeRegression` is the only event legal from terminal state; outcome labels are "the label source, never the merge itself"), `plans/cybernetic-factory-management.md` (§3 S3\* audit row, §5 line 221: "if approval minutes dominate the human budget, raise tier thresholds (let lower-variety tasks self-approve under policy) rather than approving faster" — the repo's own seed for this ladder), `docs/factory-audit.md` C-H4 (prior art: risk-tiered approval set by the change, always-human paths, bot approval never counts as human, approval scoped to one commit), `docs/ops-quarterly.md` + `docs/drills.md` (the rituals the ladder must ride, not duplicate), `config/repos.toml` (registry surface + factory protected paths), `docs/m6-review`-era `plans/M6CloseOut.md` (no actuator reopens a `Merged` row — detection-without-response is the live status quo), and Trilium `notes/factory` (handoff `m5-next-2026-12-03.md`; no prior trust-ladder decision exists — this is new S5 design space, nothing to contradict).

Evidence instruments that already exist and need no new collection:
- **Outcome watch**: `OutcomeRegression` events, `detect_outcome_regression` (factory-github), per-repo `outcome_watch_days` (default 7).
- **Drift**: `ScopeDriftDetected` per task, `Store::drift_stats` (lifetime, per repo), `drift_warn_threshold`.
- **Flakes**: `CiCompleted { head_sha, green }` pairs — same-SHA red→green is the flake signal, already in the event log.
- **Spot audits**: `spot_audit_pass` every `spot_audit_every` (default 10) merged tasks, randomized, out-of-round, informational by construction.
- **Reviewer accuracy**: `FalsePositive` rows / Laya dataset.
- **Overhead**: verification-overhead ratio per tier (ceiling 3.0).

## Design

### Rungs (two independent dials, earned separately)

- **L0 — default, today, forever unless earned**: human approves plan (`factory approve`, hash-bound), human merges.
- **L1 — earned plan auto-approval** for a named class: the flow records `PlanApproved { actor: "trust:<class>@<evidence-hash>" }` instead of parking for a human. Human `factory approve` stays legal on any task at any time — auto-approval never removes the human's button, only adds a machine path.
- **L2 — earned merge execution** for a class that held L1 for ≥90 days with zero revocations: the factory acts on `merge_ready` instead of parking in `AwaitingMerge`. Strictly downstream of L1; never granted without it.

There is **no L3**. The always-human list (§7 of the spec) is closed and rule-based, not evidence-based.

### Task class — mechanical, human-declared, narrow

Class = registry-declared entry: `{ name, globs (scope-shape predicate), max_files, max_lines }`, same segment-glob semantics as `scope_paths`/`protected_paths` (8A §4). Hard validity rules, enforced at registry load (strict-parse culture — an invalid class is a load failure, never a silently ignored knob):
- **Tier-1 only.** A class whose tier gate is not Tier1 is invalid. (The gap is explicitly about "proven-mechanical Tier-1 work".)
- **Class globs ∩ protected_paths = ∅.** A class may never include a protected path; intersection ⇒ load failure.
- The class table is registry data = S5 policy = protected path (`config/repos.toml` is protected in every repo entry). Editing it is a human commit.

Membership is evaluated at plan-approval time against the plan's declared `scope_paths` + shape limits, and post-hoc against the actual `git diff --name-only base...head` with the same `plan::scope_drift` machinery — no new predicate language, reuse what exists.

### Graduation evidence (rung A → L1)

Per class, over the trailing window — **≥20 merged class tasks AND ≥90 days since the class's first task, whichever is later** (sample-size honesty: the factory runs ~1–3 PRs/week total, so no class graduates for months; that is the point, and the spec says so):
1. **Outcome**: zero `OutcomeRegression` on any class merge within its watch window (window extended to 14d for graduated classes).
2. **Drift**: zero `ScopeDriftDetected` on class tasks, lifetime — drift on a class task means the class predicate lied.
3. **Flakes**: zero same-SHA CI red→green on class PRs.
4. **Spot audits**: zero blocking findings on audits drawn from the class; **≥3 audits must have sampled the class** before L2 (randomized cadence keeps sampling honest; the randomized path can't be aimed).
5. **HumanQuestion rate** ≤10% of class tasks — a class that constantly needs human answers is not mechanical.
6. **Overhead**: class verification-overhead ratio within the repo ceiling (default 3.0) — the ladder must not save human minutes by burning tokens.

**Rung B (L1→L2)** additionally requires: ≥90 days at L1 with zero revocations; all rung-A evidence still clean; and a **human branch-protection act** — 11A §3 says branch protection makes agent tokens physically unable to merge, so L2 activation requires the operator to change GitHub rulesets out-of-band (a human-only, recorded act; the factory can never request or apply it). The spec states plainly that L2's safety story is **detection-without-response** (outcome regressions are detected, the human reverts — M6CloseOut C2: no actuator reopens a `Merged` row); L2 activates only if the operator accepts that, otherwise it stays "designed, not activated" — recorded as a permanent state, not a gap.

### Instant revocation (any single event ⇒ class drops to L0)

1. Any 8A §5 security trigger on a class task (secret, new install-script dep, new egress, auth/crypto, protected path, blocking/security finding) — task escalates through the existing path regardless.
2. `OutcomeRegression` within the extended window on a class task.
3. `ScopeDriftDetected` on a class task.
4. Blocking finding from a spot audit of a class merge.
5. Same-SHA CI flake on a class task (the class's CI signal is not trustworthy).
6. `HumanTakeover` / `HumanRejection` escalation on a class task, or any explicit human revocation (future `factory trust revoke`; registry edit of the class table).
7. Reviewer tier-raise on a class task (the class was wrong about this task).
8. **Rules changed**: any edit to the class table, `protected_paths`, tier rules, or thresholds ⇒ **all** classes drop to L0 (evidence predates the rules). Re-graduation after any revocation requires a fresh full evidence window — no snap-back.
9. **Staleness lapse**: no class merges within 60 days ⇒ authority lapses ("absence is never permission" — a ladder that decays without evidence is safe by default).

Revocation is **class-level and mechanical; task-level anomalies always park to the human exactly as today**. The S3\* invariant is honored explicitly in the spec: aggregate evidence changes *authority*, never the fate of an individual task (8A §4: "a board-level number must not park a task that did nothing wrong").

### Always-human, forever (rule-based, not evidence-based)

1. Protected-path changes (forced Tier3, existing 8A §4/§5 machinery unchanged).
2. Security escalations + Tier-3 acknowledgments (8A §5 ack rows stay human-written).
3. The ladder itself: class table, thresholds, activation, revocation, re-enabling after revocation.
4. S5 identity changes: event enum, state machine, tier definitions (cybernetic plan §3 — "new states/paths/tiers are S5 decisions", not tuning).
5. New-repo onboarding (human writes the registry entry).
6. Tier-2/3 work — the ladder is Tier-1-only by rule.
7. Task origination — prompts stay human-written (front door untouched; gap #4 is a separate problem).
8. Deploy authority — the ladder never grants it; deploys are registry-owned (`factory deploy`), a separate mechanism.
9. Branch-protection changes (the L2 prerequisite) — human act on GitHub, out-of-band, recorded.

Plus the C-H4 invariants carried verbatim: **bot approval never counts as human** (the `trust:<class>@<evidence-hash>` actor is structurally non-human and can never satisfy a human-actor predicate — notably 8A §6 tier-lowering, which stays human-only); **approval scoped to one plan hash** (drift revocation unchanged); **set by the change, not the author** (class is a function of the diff's shape, nothing about who/what wrote it).

```mermaid
stateDiagram-v2
    L0: L0 human-approve + human-merge (default)
    L1: L1 auto-approve, human merges
    L2: L2 auto-approve + auto-merge
    [*] --> L0
    L0 --> L1: rung A evidence (≥20 tasks ∧ ≥90d, all gates clean)
    L1 --> L2: rung B (≥90d at L1, clean) + human branch-protection act
    L1 --> L0: any single trigger / staleness / rules-changed
    L2 --> L0: any single trigger / staleness / rules-changed
    L0 --> L0: re-graduation needs a fresh full window
```

### Falsification criteria (what kills the ladder even if evidence says "graduate")

- **F1 Signal absence**: after two quarters of graduated classes, post-graduation regression/drift rates indistinguishable from matched non-graduated Tier-1 tasks ⇒ the evidence carries no signal; freeze all classes at L0. Measured by splitting `OutcomeRegression`/`ScopeDriftDetected` queries by class.
- **F2 Audit blindness**: a `docs/drills.md`-style drill injecting a known-bad merged change into a scratch store is not flagged by the spot-audit path ⇒ audits are decorative (S3\* R3: "make it informational, not punitive, or the channel lies"); audits come out of the graduation requirements.
- **F3 Human-minutes inversion**: human-minutes-per-PR (the cybernetic §5 sensor) rises post-activation vs. baseline ⇒ the ladder manages the human, not the agents; suspend.
- **F4 Label-effect gaming**: Laya quality scores on class tasks trend down vs. non-class, or planner scope-shaping concentrates work into classes ⇒ the ladder selects for thin plans (ops-quarterly already names this label effect); freeze.
- **F5 Whiplash**: a class revoked and re-graduated twice within one window ⇒ thresholds fit noise; freeze the class at L0.
- **F6 Detection-without-response**: if the operator refuses the L2 caveat, L2 stays designed-not-activated permanently — recorded, not papered over.
- **F7 Prematurity meta-criterion**: if after 12 months no class is within reach of the evidence windows (factory too small), the honest conclusion is the gap report's own — human approval is right at personal scale; record that reading in the spec so it doesn't rot into cargo cult.

## Deliverables

1. **`docs/specs/15A-trust-ladder.md`** (new; 15A is the next free number after 8A/11A/12A/13A/14A). Status section declares **PROPOSAL — unenforced**. Outline: §0 status; §1 problem + scope (cites README:3, 8A §3, 12A §2, cybernetic §5, audit C-H4, gap P3.9); §2 vocabulary (class, rung, evidence window, actor strings); §3 classes (registry-declared, validity rules, Tier-1-only, protected-disjoint); §4 rung A (evidence, enforcement point, override-always-legal); §5 rung B (+ branch-protection prerequisite, detection-without-response caveat); §6 revocation + lapse + rules-changed; §7 always-human list; §8 invariants the ladder must never break (S3\*, human-actor predicates, hash-scoped approval, tier-lowering human-only); §9 falsification criteria F1–F7 with observable triggers + measurement source; §10 activation procedure (human steps per class, recorded in the plans/ decisions log, drills.md dormant-control drill for the audit channel); §11 explicit non-goals (no new events, no registry keys, no CLI surface in this change).
2. **`crates/factory-core/src/trust.rs`** (new, inert). Pure, IO-free, async-free — the factory-core contract. Contents: `TrustClass` + validity check against `protected_paths`/tier (reuse `plan::scope_drift` glob semantics, no new predicate language); `TrustAuthority { approval, merge }`; an `Evidence` struct of per-class counters (merged tasks, regressions, drifts, flakes, audit draws/failures, HumanQuestion count, last-merge time); pure predicates `graduation_ready(evidence, thresholds)` and `revoked_now(evidence)` encoding §4–§6 exactly. **Inert means inert**: module doc comment says so; zero callers outside its own tests; no `TaskEvent`/`TaskState` variants added (event enum is S5 identity — activation is a future decision); no registry keys; no CLI surface. The module is the falsification harness in code: the gap report's own critique (line 48, "criteria→evidence binding is LLM-judged prose") is the reason the rules ship testable from day one — activation later becomes wiring, not redesign.
3. **`crates/factory-core/src/lib.rs`**: one line, `pub mod trust;`.

## Files touched

| File | Change |
| --- | --- |
| `docs/specs/15A-trust-ladder.md` | new — the design (primary deliverable) |
| `crates/factory-core/src/trust.rs` | new — inert pure predicates + tests |
| `crates/factory-core/src/lib.rs` | +1 `pub mod trust;` |

Deliberately untouched: README (its "humans approve plans and merge PRs" stays true; layout-table addition deferred to the activation PR), `config/repos.toml` (no knobs yet — a knob with no reader violates the repo's own `drift_warn_threshold` precedent, where the knob sits where the human reads it), factory-cli/orchestrator/store/verify (no actuator). Both touched crate paths and `docs/specs/**` are factory protected paths ⇒ tier3.

## Test strategy

- `trust.rs` unit tests, failing-then-green per AGENTS.md rule 5, one per spec rule: class ∩ protected ⇒ invalid; Tier≥2 class ⇒ invalid; each single revocation trigger ⇒ revoked; staleness ⇒ lapsed; rules-changed ⇒ all revoked; graduation requires **all** gates (each gate individually insufficient — one missing ⇒ not ready); window honesty (19 tasks or 89 days ⇒ not ready); actor string is structurally non-human.
- Spec↔code 1:1: the spec's revocation table names the test for each row.
- Inertness proof: `grep -rn "trust::" crates/` hits only `factory-core/src/trust.rs` + the lib.rs mod line; `git diff --stat` shows exactly the three files.

## Verification evidence plan

1. `make test` (workspace, in-container) — green, including new trust tests.
2. `make clippy` (`-D warnings`) + `make fmt` — clean.
3. Grep inertness proof + diff-stat proof above.
4. Spec checklist: every falsification criterion has an observable trigger and a named measurement source from existing store data; every revocation row has a test; the status section says unenforced.
5. Negative proof: `config/repos.toml`, `factory-cli`, `factory-orchestrator`, `factory-store`, `factory-verify` diffs empty; no new event/state variants (`grep -n "Trust" crates/factory-core/src/event.rs crates/factory-core/src/state.rs` empty).

## Assumptions

1. **The inert slice is justified** (task allows it conditionally): the repo's iron rule "security is mechanical, not advisory" plus its prose-contract weakness argue for shipping the rules as tested predicates, not prose only. The module is separable — if the approval gate rejects code, the docs-only spec stands alone as the deliverable.
2. Evidence-window numbers (20 tasks / 90 days / 60-day lapse / 14-day extended watch / 10% HumanQuestion cap) are conservative first values, recorded in the spec as tuning targets for the quarterly regulator review (`docs/ops-quarterly.md`), not frozen constants.
3. Activation is out of scope forever-from-this-PR: no actuator, no event, no knob ships now; the spec's §10 is the human procedure when (if) the owner decides to activate a class.
4. L2's branch-protection prerequisite stays a human out-of-band act by design — the factory never requests or applies ruleset changes.

## Non-goals

- No model routing, no triage front door (gaps 1/4 — separate).
- No change to `merge_ready`, drift machinery, tier rules, or the event enum.
- No multi-operator/per-person permissions (single-operator assumption, gap 12 — the ladder is per task-class, not per-person).

## Scope

- `docs/specs/15A-trust-ladder.md`
- `crates/factory-core/src/trust.rs`
- `crates/factory-core/src/lib.rs`

## Protected paths declared

- `docs/specs/**`
- `crates/factory-core/**`

## Acceptance criteria

- docs/specs/15A-trust-ladder.md exists, declares PROPOSAL/unenforced status, and contains: rung definitions (L0/L1/L2), graduation evidence requirements, instant-revocation list, always-human list, activation procedure, and falsification criteria F1–F7 each with an observable trigger and a measurement source drawn from existing store data
- The spec claims no evidence collection that does not already exist or is not derivable from existing store data (OutcomeRegression events, drift_stats, CiCompleted same-SHA pairs, spot-audit verdict rows, FalsePositive rows)
- crates/factory-core/src/trust.rs is declared in lib.rs, contains no IO/async, and its tests pin: class∩protected_paths⇒invalid; Tier≥2 class⇒invalid; each single revocation trigger⇒revoked; staleness⇒lapsed; rules-changed⇒all revoked; graduation requires every gate (each gate individually insufficient)
- Inertness: trust:: symbols referenced only inside factory-core (module + its tests); zero references from factory-cli/orchestrator/store/verify; no new TaskEvent or TaskState variants; config/repos.toml unchanged; factory CLI behavior byte-identical (existing suite green)
- make test, make clippy (-Dwarnings), and make fmt pass in-container
- Spec revocation table is 1:1 with tests in trust.rs (each row names its test)

