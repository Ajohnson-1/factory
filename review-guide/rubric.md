# Finding-classification rubric — the judgment layer

**Rubric version: 1.0** (2026-12-15) · gap G5 formalization
(`research/ai-evals-course-gap-report-2026-12-14.md` M3, as carried by the
approved plan). This file is the judgment layer for finding labels: what
earns each class and severity, worked from real in-repo findings.

Every reviewer run mounts this directory read-only at `/review-guide`
(`crates/factory-orchestrator/src/flow.rs:784` `review_guide_mount`; the
spawn constraint at `crates/factory-orchestrator/src/review.rs:1621` tells
reviewers to apply this path map and name the docs applied). The rubric
joins `review-guide/maintainability.md` as the second cross-cutting guide:
it matches every finding, not a path.

## How to use this rubric

**PASS/FAIL semantics.** For every entry, PASS = the label is earned on
this candidate finding (file it this way); FAIL = not earned (reclassify
or drop). Each entry is therefore a pre-filing self-check — "Classify, do
not complain" made operational — and a labeling standard for future
human-alignment work (gap G2). Entry ids (R1–R7) and per-entry versions
are stable anchors; downstream pinning (gap G6) keys on them.

**Entry shape.** Six parts, in order: definition (one sentence,
observable) · PASS criteria · FAIL criteria · edge-case rules · examples
(≥2 PASS + ≥2 FAIL, ≥1 borderline per entry, every example citing a real
in-repo source) · ignore-list. Each entry carries its own `version:`.

**Relationship to the mechanical contract.** The machine side of findings
lives in `docs/specs/8A-verification-contracts.md` §2 and
`crates/factory-core/src/finding.rs` (enums, `dedup_key()`, `blocks()`)
and `crates/factory-verify/src/lib.rs` `consolidate()` (routing). This
rubric **cites and never restates** that contract — the single exception
is the one quoted `blocks()` line in R7, which reviewers need in one
place. Where this file and the spec/code disagree, spec/code wins; the
disagreement itself is a finding (a defect in this doc).

**Versioning.** Per-entry versions plus the file-level version in this
header. A **major** bump = a definition or PASS/FAIL criterion changes; a
**minor** bump = an edge-case rule or example is added. Every bump adds
one row to the changelog table at the end of this file. The rubric
started at 1.0; the file version bumps with any entry bump.

**Board-era mapping assumption.** The m4/m5/m6 review docs
(`plans/m4-review-findings-2026-12-02.md`,
`plans/m4-review-round2-2026-12-02.md`,
`docs/m5-review-round{1,2}-2026-12-03.md`,
`docs/m6-review-round{1,2}-2026-12-03.md`) use board-era MAJOR/MINOR
headings. Those headings map ≈ severity `major`/`minor` in the Rust
`Severity` enum; blockingness in the current vocabulary is a class
question (`blocking_defect`), not a heading. Examples below are cited as
shapes from those findings, labeled in the current vocabulary.

---

## R1 — `blocking_defect` · version: 1.0

**Definition.** The diff ships a break of a behavior the plan or the repo
contract promises — a wrong result, a broken invariant, a stalled
pipeline — and the break is fixable by the implementer, so the round must
stay open until it is fixed or honestly recorded as a deviation.

**PASS criteria.**

- The diff ships a break of a behavior the plan or repo contract promises
  (wrong result, broken invariant, stalled pipeline).
- The fix is implementer-side — no human decision needed.
- The round stays open until the fix (or an honestly recorded deviation)
  lands; the implementer fix batch addresses it (8A §1.6).

**FAIL criteria.**

- Preference, taste, or style with no promised behavior behind it.
- Hardening idea not tied to a shipped break (→ R2).
- Doc drift the plan explicitly scoped out of the diff.
- Debt the diff neither touches nor worsens — untouched pre-existing
  debt is out of scope for every reviewer.
- Anything needing a human decision (→ R3).
- Out-of-plan scope — that is the drift/plan path (8A §4), not a defect
  filing.

**Edge-case rules.**

- A defect whose remedy is a human decision is `human_question` with
  blocking/security severity (R3 + R7), not `blocking_defect`: the fix
  batch never receives a human question (8A §2:61-63).
- "Fix it, or record the honest deviation" discharges the finding: the
  m5 round-1 header prescribes exactly that ritual
  (`docs/m5-review-round1-2026-12-03.md`), and the class stays earned
  while the break stands.
- Three reviewers reporting the same break at the same site collapse to
  one work item — class is part of the dedup key (R7).

**Examples.**

PASS:

1. `blocking_defect` — `docs/m5-review-round1-2026-12-03.md` finding 6:
   the regulator latch trips on every rejected append (`worker.rs:2196`
   as cited by the finding), so a benign human race (cancel/resolve/
   takeover against a since-closed row) stalls claiming daemon-wide —
   the 12A interrupted≠failed contract (`docs/specs/12A-orchestration-
   recovery.md` §4) broken by a widened trip surface. Round 2 confirmed
   the fix: "reg fully removed from the append surface; trip class is
   projection≠replay only" (`docs/m5-review-round2-2026-12-03.md`,
   Confirmed good).
2. `blocking_defect` — `plans/m4-review-round2-2026-12-02.md` finding 1:
   the factory merge guard is non-functional in its dominant states
   (`review.rs` `is_factory` arm vs `state.rs` — from `PrOpen`/
   `AwaitingMerge` the append is invalid, the row never parks, and
   `write_escalation` rewrites a packet every tick). A mechanical
   guarantee that never fires in its dominant states is a shipped break
   of the contract it exists to keep.
3. `blocking_defect` — `plans/m4-review-findings-2026-12-02.md` finding
   4: the PR body breaks out of the re-check heredoc
   (`.github/workflows/recheck.yml`) — agent-shaped PR text executes as
   shell in the judge job. Also a fired security trigger (R6); filed
   here as the shipped break it is.

FAIL (borderline):

1. Borderline — `docs/m5-review-round1-2026-12-03.md` finding 9: budget
   caps retouched without a Decisions-log entry. Reads like a contract
   violation ("budget-cap numbers are not touched this milestone"), but
   the cap change was legitimate recalibration with the reasoning
   recorded afterward (`docs/m5-exit-runs.md` X1 item 3, and the
   m5-round2 confirmation that the Decisions-log entry now exists); what
   the finding actually caught is a missing record → `minor` /
   `non_blocking_suggestion` (R2), not a shipped break.
2. Borderline — `docs/m5-review-round1-2026-12-03.md` finding 13:
   `compose.yaml:101` loop is `sleep 86400` (daily) while three other
   places say weekly. Doc disagreement with no shipped break until
   someone acts on the comment → `minor`, not a defect.

**Ignore-list.**

- Preference/taste/style — no promised behavior behind it.
- Hardening ideas ("consider adding X") — R2 if real and observable.
- Doc drift the plan scoped out; untouched pre-existing debt.
- Human decisions and risk acceptances — R3.
- Scope violations as such — the drift mechanism (8A §4) owns those; do
  not file them as defects.

---

## R2 — `non_blocking_suggestion` · version: 1.0

**Definition.** A real, observable improvement inside the diff — or one
the diff makes load-bearing — that the round merges through unfixed:
handed to the implementer fix batch as an optional item, with no human
decision needed.

**PASS criteria.**

- Real and observable: a named site and a named consequence.
- In scope (touched by the diff) or made load-bearing by the diff.
- The round merges through unfixed; the fix batch takes it or leaves it
  at its discretion (8A §2:59-60).
- No human decision required.

**FAIL criteria.**

- Must-fix — that is R1; it stays open, so it is not a suggestion.
- Human decision — that is R3; it routes to the human, never the batch.
- Complaint without named evidence — the maintainability guide's
  evidence format: no named duplicate/caller/convention means complaint.
- Untouched pre-existing debt.

**Edge-case rules.**

- Severity `info`/`minor`/`major` with this class never blocks;
  severity `blocking`/`security` on anything does — pick severities
  deliberately (R6).
- Class is part of the dedup key: the same site filed under two classes
  is two work items (R7).
- "Made load-bearing by the diff" is the in-scope extension: the diff
  did not touch the stale line, but the diff's new claims now depend on
  it — laya task 5's test-count finding
  (`eval/laya-x.jsonl`, task_id 5, `backend/src/api/auth_tests.rs:703`:
  the gap predates the round, "but the repair commit's count now depends
  on it") is that shape.

**Examples.**

PASS:

1. laya task 4 (`eval/laya-x.jsonl`, task_id 4, finding at
   `floorplan/README.md:31`): stale route count — "the implementer
   correctly did not touch it … Worth syncing in a follow-up". The
   correctness verdict on that round is `approved: true` (verified in
   the export): the round closed with the finding open; it rides the fix
   batch at discretion.
2. laya task 9 (`eval/laya-x.jsonl`, task_id 9, `AGENT.MD:105`): head
   commit identity lowercase `factory` vs the Identity rule's `Factory`
   — "Metadata-only, behaviorally inert, and history is already pushed,
   so it cannot block merge".
3. laya task 9 (`eval/laya-x.jsonl`, task_id 9,
   `backend/src/config.rs:384`): `admin_cookie_secure` defaults false —
   "documented and env-driven, so not a defect": a real, observable
   hardening opportunity, not a break.

FAIL (borderline):

1. Borderline — laya task 5 (`eval/laya-x.jsonl`, task_id 5,
   `backend/src/api/auth.rs:42`): the secret-shaped literal. Dead
   synthetic code suggests low severity, but a security trigger fired
   and the disposition (accept the fallback admin credential, or fail
   closed) is a human decision → R3 `human_question` with severity
   `security`; the security verdict on that round is `approved: false`
   (verified in the export). Not a suggestion.
2. Borderline — `docs/m5-review-round1-2026-12-03.md` finding 3: deploy
   verify probes a different systemd unit than the self driver arms
   (`verify.rs:91 SELF_UNIT = "factory"` vs `selfdrv.rs:36 UNIT =
   "factory-daemon.service"`, as cited by the finding). Looks like a
   constant rename, but the mismatch breaks the self-verify lane and
   each side's tests pin its own spelling, so CI can't catch it → it
   must-fixes via class `blocking_defect` (severity `major` per R6's
   mapping of the doc's MAJOR heading; R6 edge rule: `blocks()` reads
   class and severity independently). Filing it as a non-blocking
   suggestion is FAIL.

**Ignore-list.**

- Must-fix items and human-decision items — they have their own classes.
- Complaints without a named site and named consequence.
- Untouched pre-existing debt.
- Prose style and formatting the formatters already handle.

---

## R3 — `human_question` · version: 1.0

**Definition.** A disposition only the human can make — risk acceptance,
scope, a protected-path gate — asked self-contained in `rationale`; it
routes to the human and never enters the implementer fix batch.

**PASS criteria.**

- The disposition is genuinely the human's: risk acceptance, scope, or a
  protected-path gate (8A §4–§5 territory).
- Self-contained in `rationale` — the question and its context live in
  the finding, never as prose outside the verdict JSON.
- Never enters the fix batch: `consolidate()` routes this class to
  `questions` (`crates/factory-verify/src/lib.rs:61-90`; 8A §2:61-63).

**FAIL criteria.**

- The plan, the repo, or the state machine already answers it.
- Implementer-fixable (→ R1 or R2).
- A complaint dressed as a question ("shouldn't this be cleaner?").

**Edge-case rules.**

- A `human_question` can still block: severity `security`/`blocking` +
  this class → `blocks()` true, counted in `blocking`, carried in
  `questions`, never in `suggestions` (`consolidate()` doc + code,
  `crates/factory-verify/src/lib.rs:61-90`).
- A `major` `human_question` does NOT block: the gate reads severity and
  class only; routing to the human is a separate mechanism (AskPending).
  Live proof: `docs/m5-exit-runs.md` X1 — the correctness reviewer
  approved the round with a `major`/`human_question` open, and #4
  merged.
- Never use it to dodge a decision the plan authorizes — the reviewer
  prompts: prefer `changes` + findings when the defect is real but
  describable.

**Examples.**

PASS:

1. laya task 5 (`eval/laya-x.jsonl`, task_id 5,
   `backend/src/api/auth.rs:42`, severity `security`): FALLBACK_ADMIN_TOKEN
   — "Is a fixed, publicly readable fallback admin credential acceptable,
   or must boot fail-closed when BOOTSTRAP_ADMIN_TOKEN is absent?" Risk
   acceptance only the human can make.
2. Borderline — laya task 9 (`eval/laya-x.jsonl`, task_id 9,
   `deploy/docker-compose.yml:29`, severity `security`): comment-only
   protected-path touch — "The delta itself is benign … but a
   protected-path disposition is a human gate decision, not mine to
   clear." A trivially safe diff still routes to the human: the gate is
   about the path, not the content.
3. `docs/m5-exit-runs.md` X1: the PR's BASE (master) predates the
   `factory-deploy` crate the new README section documents — a
   scope/rebase decision for the human; the doc calls the finding
   "exactly right", and the round approved with it open (major
   severity: reaches the human without blocking).

FAIL (borderline):

1. Borderline — "should budget caps be retouched?" when the plan's
   Decisions-log ritual already prescribes recording it
   (`docs/m5-review-round1-2026-12-03.md` finding 9): the process
   answers the question; there is no human disposition left to make.
2. `docs/m6-review-round1-2026-12-03.md` finding 4: P2's approve-voice
   signal names an event that cannot exist at approve time
   (`OutcomeRegression` is legal only as a `Merged` self-transition,
   `state.rs:119-143` as cited by the finding); the state machine
   answers what the honest signal is (`drift_stats`) → plan defect to
   fix, not a question to ask.

**Ignore-list.**

- Questions the plan, the repo, or the state machine already answer.
- Defects the implementer can fix without a policy call.
- Escalation-shaped prose outside the verdict JSON — the verdict
  contract forbids it; every statement lives inside the JSON.

---

## R4 — `false_positive` · version: 1.0

**Definition.** A human-applied, after-the-fact reclassification: the
finding's observable claim is false at the frozen SHA, the row is
reclassified (`factory finding <id> false-positive`,
`crates/factory-cli/src/main.rs` `Finding` override), drops from the
open-blocking count, and feeds the reviewer-accuracy dataset.

**PASS criteria (human-applied only).**

- The finding's observable claim is false at the frozen SHA — not merely
  unimportant, not merely disliked.
- The human reclassifies the row after the fact; it drops from
  `open_blocking_count` and feeds the reviewer-accuracy dataset — the
  Laya miss/false-positive rates are computed from these rows rather
  than from re-reviewing merged code (8A §2:64-66).

**FAIL criteria.**

- Severity/class disagreement without a false claim — re-pick the label
  instead; the row stays for accuracy stats.
- "Fixed in a later round" — superseded ≠ reclassified: both drop a row
  from `open_blocking_findings`, but the reclassified row stays for
  accuracy stats (8A §2:67-69).
- Findings on stale SHAs — they never entered consolidation (8A §1.4
  construction error); there is nothing to reclassify.

**Edge-case rules.**

- Reviewers MUST NOT self-file it: all three reviewer prompts reserve
  the class for the human's override.
- A mechanical trigger firing on a synthetic value: the trigger behavior
  stays correct (the pattern scan is mechanical); the finding's exposure
  claim may still be false → the human reclassifies the exposure claim,
  not the trigger.

**Honesty note.** Zero reclassified rows exist in any export today
(verified 2026-12-16: zero hits for `reclassif`/`false_positive` in
`eval/laya-x.jsonl`). The examples below are shapes drawn from real
findings, not observed reclassifications.

**Examples.**

PASS (shapes, per the honesty note):

1. Borderline — laya task 5's SampleToken finding
   (`eval/laya-x.jsonl`, task_id 5,
   `backend/src/api/auth.rs:42`): the pattern hit is true, but the
   finding's exposure claim — "once wired into boot code, a production
   deployment missing the env var would accept this repo-known literal"
   — is conditional on code that does not exist; the shape a human would
   plausibly reclassify as sample/dead-code.
2. The line-drift shape: a rationale citing a line whose content
   contradicts it at head (the finding was filed against a checkout
   that is not the frozen SHA) — the observable claim is false at the
   frozen SHA.

FAIL:

1. `docs/m5-review-round1-2026-12-03.md` finding 7 (SHIPPED fixture
   drifted from `config/repos.toml`): "I think it's unimportant" is
   severity disagreement — the claim (the pinning test's assertion is
   false against the shipped file) is true at head. Reclassifying hides
   a true finding from the accuracy stats.
2. laya task 9's commit-identity suggestion (`AGENT.MD:105`): the round
   merged through with it open — indifference is not a reclassification;
   the row stays.

**Ignore-list.**

- Reviewer self-filing — the class is reserved for the human.
- Superseded rows (fixed in a later round).
- Stale-SHA findings — they never reached consolidation.
- Severity preferences dressed as falsity.

---

## R5 — `maintainability` · version: 1.0

**Definition.** The diff works and checks go green, yet the repo is
measurably harder to change — a named duplicate, dead weight,
unexercised knob, or test asserting nothing — and the damage was
introduced or worsened by this diff.

**PASS criteria.**

- The finding names a scoring-guide criterion 1–6 violation
  (`review-guide/maintainability.md`: six-month readability, dead weight
  deleted in the same commit, no second convention, repo vocabulary,
  complexity paid for by a caller today, tests readable as contracts).
- The damage is introduced or worsened by this diff (the guide's "Paths
  to skip" bound).
- Evidence format carried: `file:line` at the frozen head SHA + the
  named duplicate, caller list, or convention violated.

**FAIL criteria.**

- Behavior bugs — correctness owns them.
- Attack surface — security owns them: "filing one here is a scope
  violation, not a bonus" (`review-guide/maintainability.md`, Paths to
  skip).
- Preference without evidence — "could be cleaner" with no named
  duplicate/caller/convention is a complaint, not a finding (guide
  evidence format).
- Debt outside the diff.

**Edge-case rules.**

- This class never blocks alone (8A §2:47-48): it blocks only via
  severity `blocking`/`security` — actively-damaging reads as the
  blocking tier, preference reads as `non_blocking_suggestion`
  (`review-guide/maintainability.md`, Severity).
- Class is part of the dedup key: the same site filed under two classes
  is two rows (R7).

**Examples.**

PASS:

1. `docs/m5-review-round1-2026-12-03.md` finding 5: self-driver rollback
   remnants kept dead-by-design with no caller (`selfdrv.rs:112`
   detached-HEAD attach branch, `:186` guard accepting
   `action:"rollback"`, as cited by the finding) — "Wire self rollback,
   or delete the unreachable remnants": scoring-guide criterion 2 (dead
   weight the diff introduces is deleted in the same commit).
2. Borderline — `docs/m5-review-round1-2026-12-03.md` finding 10:
   `max_parallel_tasks = 0` silently starves all claiming forever,
   "unlike siblings where 0 = documented opt-out" (`worker.rs:1816`,
   `:1924`, as cited by the finding). Reads like a starvation defect;
   the fix is "Reject 0 or document it as pause-claiming" — a semantics
   decision the diff left unmade, so the maintainability shape
   (undocumented knob, criterion 5) is the honest home, at minor
   severity.

FAIL:

1. `plans/m4-review-findings-2026-12-02.md` finding 1: egress chain
   rebuild transiently fail-open (`egress.rs` `-F` then ~8 separate
   `iptables` processes) — a behavior/security defect. Filing it as
   maintainability ("the firewall code is hard to follow") is the scope
   violation the guide names.
2. "Could be cleaner" with no named duplicate, caller, or convention —
   complaint, not finding (`review-guide/maintainability.md` evidence
   format).

**Ignore-list.**

- Behavior bugs and attack surface — other reviewers' classes.
- Untouched pre-existing debt.
- Formatter-handled prose style.
- Scoring weights — the guide keeps them private by design.

---

## R6 — severity ladder · version: 1.0

**Definition.** The honest weight of a finding on the ordered ladder
`info < minor < major < blocking < security` (`Severity` enum,
`crates/factory-core/src/finding.rs:20-28`), picked per level by the
observable criteria below — the gate's input half; class (R1–R5) is the
other half, and `blocks()` reads both (R7).

**PASS criteria** — the severity matches the level's observable criteria,
with the cited example as reference shape:

- `security` — an 8A §5 trigger fired (secret in diff, auth/crypto
  touched, new egress, install-script dependency, protected path,
  high-severity finding), or an exploitable breach. Example: laya task
  5's secret-shaped literal (`eval/laya-x.jsonl`, task_id 5,
  `backend/src/api/auth.rs:42`); `plans/m4-review-findings-2026-12-02.md`
  finding 4's heredoc breakout (agent-shaped PR text executing as shell
  in the judge job).
- `blocking` — ships a break of a mechanical contract on merge.
  Examples: `plans/m4-review-round2-2026-12-02.md` finding 1 (merge
  guard never fires in its dominant states);
  `docs/m5-review-round1-2026-12-03.md` finding 6 (regulator latch
  stalls the daemon on a routine human race).
- `major` — a real defect degrading a real artifact or contract, not by
  itself a merge-stopper, or fixable with an honestly recorded deviation.
  Examples: `docs/m5-review-round1-2026-12-03.md` finding 1 (judge
  digest reads the wrong nesting — "the milestone's scored artifact is
  degraded"); finding 3 (wrong systemd unit probed — the doc's MAJOR
  heading, mapping to `major` per the preamble; its blockingness came
  through class, R2's FAIL example).
- `minor` — drift, footgun, hygiene: no shipped break. Examples: laya
  task 4's stale route count (`floorplan/README.md:31`); laya task 9's
  commit identity (`AGENT.MD:105`);
  `docs/m5-review-round1-2026-12-03.md` finding 7 (fixture drift).
- `info` — awareness-only; defined by rule. Honesty note: no
  `info`-severity finding exists in the current history
  (`eval/laya-x.jsonl`, 10 tasks: observed severities are `minor` ×5 and
  `security` ×2, nothing else); this level is stated by rule, not yet
  exercised.

**FAIL criteria.**

- Inflated severity "to be safe" — the correctness/maintainability
  prompts: over-flagging clean work is its own defect.
- Softened severity on a fired trigger — the security prompt: never drop
  a fired trigger because the diff looked otherwise clean.
- Downgrade to dodge the round budget (`MAX_REVIEW_ROUNDS = 3`,
  `crates/factory-core/src/state.rs:30`).

**Edge-case rules.**

- Severity and class are orthogonal: `blocks()` reads both (R7). A
  `major` finding with class `blocking_defect` blocks; a `security`
  finding with class `human_question` blocks and routes to the human.
- `security` severity also feeds the escalation gate (8A §5): only a
  human acknowledgment clears it — no verdict, no later commit, zeroes
  the counter.
- Board-era MAJOR/MINOR headings map ≈ `major`/`minor` (preamble); never
  read a doc heading as a class.

**Examples.**

PASS:

1. laya task 5 (`eval/laya-x.jsonl`, task_id 5): `security` — trigger 1
   fired on a credential-shaped string; the finding carries the trigger
   severity whatever its exposure turns out to be.
2. `docs/m5-review-round1-2026-12-03.md` finding 6: `blocking` — a
   mechanical contract (claiming stops only on genuine anomalies, 12A)
   breaks on merge and stalls the daemon.

FAIL (borderline):

1. Borderline — labeling a fired trigger `minor` because "the string is
   obviously a sample": the trigger behavior is mechanical (R4 edge
   rule); the exposure judgment belongs to the human reclassification,
   not to the severity pick.
2. Inflating a hygiene finding to `blocking` "to make sure it gets
   fixed": the fix batch takes optional items at its discretion; a
   `minor` suggestion with a named consequence is the honest pick (the
   prompts' anti-inflation rule).

**Ignore-list.**

- Severity inflation and softening — both prompt rules.
- Class questions dressed as severity questions (R1–R5).
- Risk-tier changes — that is `tier_raise`, a separate field with its own
  rules (8A §6).

---

## R7 — the `blocks()` gate · version: 1.0

**Definition.** The single mechanical rule for whether a finding keeps
the round open, quoted here once as the rubric's reference —
`docs/specs/8A-verification-contracts.md` §2:53-55 and
`crates/factory-core/src/finding.rs:58-61` own it:

> `blocks()` is true iff `class == FindingClass::BlockingDefect` **or**
> `severity ∈ { Severity::Blocking, Severity::Security }`.

PASS = the finding keeps the round open. FAIL = it does not.

**PASS criteria.**

- The candidate finding's class or severity satisfies the quoted rule —
  it counts in `FindingsConsolidated { blocking }` and holds the round
  open (8A §1.5-1.6).

**FAIL criteria.**

- Neither class nor severity satisfies the rule: the round closes with
  the finding open; it rides the fix batch at the implementer's
  discretion — or routes to the human if it is a `human_question`.

**Edge-case rules.**

- Dedup key is `head_sha:file:class:line` (`Finding::dedup_key()`,
  `crates/factory-core/src/finding.rs:51-56`): class is part of the key,
  so the same site filed under two classes is two work items; three
  reviewers on the same defect at the same site with the same class
  collapse to one.
- `human_question` + severity `security`/`blocking`: counted in
  `blocking`, carried in `questions`, never in `suggestions`
  (`consolidate()`, `crates/factory-verify/src/lib.rs:61-90`).
- Supersession: fixed-in-later-round and human-reclassified-to-
  `false_positive` both drop a row from `open_blocking_findings` —
  distinct paths, and the reclassified row stays for accuracy stats
  (8A §2:67-69).
- Stale-SHA findings never reach the gate: a finding citing any SHA
  other than the frozen head is rejected as a construction error (8A
  §1.4).
- Unstructured reviewer prose is discarded, not parsed (8A §2:42-43): a
  judgment expressed outside a structured finding does not exist.
- A round with zero `blocks()` closes even with open questions:
  `AskPending` parks the task by a different mechanism (8A §2:61-63),
  not through the blocking count.
- `MAX_REVIEW_ROUNDS = 3` (`crates/factory-core/src/state.rs:30`) caps
  repeated blocking rounds: at the cap, a blocking consolidation
  escalates the task (`Escalated`, `EscalationReason::LoopCap`) — there
  is no fourth round (8A §1.7).

**Examples.**

PASS:

1. laya task 5 (`eval/laya-x.jsonl`, task_id 5): `human_question` +
   severity `security` — blocks and routes to the human at once; the
   security verdict on that round is `approved: false` (verified in the
   export), while correctness approved the same SHA.
2. `plans/m4-review-round2-2026-12-02.md` finding 1: class
   `blocking_defect` (the merge guard) — blocks on class alone.

FAIL:

1. laya task 4 (`eval/laya-x.jsonl`, task_id 4): `minor` /
   `non_blocking_suggestion` — the correctness verdict is
   `approved: true` with the finding open: the round closed, the item
   rides the fix batch at discretion.
2. Borderline — `docs/m5-exit-runs.md` X1: `major` / `human_question` — the reviewer
   approved; `major` ∉ {blocking, security}, so the gate says no, while
   routing still reaches the human. Blocking and routing are different
   questions.

**Ignore-list.**

- Re-deriving the gate — when in doubt, the quoted line and the code
  decide; this entry exists so reviewers read it in one place.
- "It feels blocking" without class/severity satisfying the rule —
  status inflation is a verdict-shape defect (the prompts: an `approve`
  carrying a blocking finding contradicts itself).

---

## Changelog

Keyed by entry id; one row per version bump (header "Versioning" rule).

| Date | Entry | Version | Change |
| --- | --- | --- | --- |
| 2026-12-15 | R1–R7 | 1.0 | Initial formalization from gap G5; examples drawn from m4/m5/m6 review rounds, m5-exit-runs, laya tasks 4/5/9 |