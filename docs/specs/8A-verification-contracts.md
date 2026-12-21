# 8A — Verification Contracts

Deterministic review-round, finding, scope-drift, and merge-readiness contracts.
Enforcement code: `crates/factory-verify/src/lib.rs`, `crates/factory-core/src/finding.rs`,
`crates/factory-core/src/plan.rs`, `crates/factory-core/src/tier.rs`, `crates/factory-core/src/state.rs`.
Companion documents: `docs/specs/11A-execution-security.md` (what is mechanically enforced at launch) and
`docs/specs/12A-orchestration-recovery.md` (how every rule below is recorded as events and survives restarts).
Nothing here depends on which agent runtime produced a verdict; `factory-agent` is replaceable infrastructure
and `factory-verify` never calls it.

## 1. The review round is one frozen head SHA

A **round** is a closed unit of work against one immutable commit:

1. The orchestrator pins the PR head SHA (`PrUpdated { head_sha }` / `PrCreated { head_sha }`).
2. `factory-verify` fetches `git diff base...sha` and runs every deterministic check against that SHA
   (build, tests, lint, protected-path policy, scope check, §4–5 below).
3. After the deterministic checks, **all applicable reviewers** (`AgentRole::CorrectnessReviewer` and, when required,
   `AgentRole::SecurityReviewer`) are dispatched concurrently, each instructed to inspect **that exact SHA**
   and nothing else. `ReviewStarted { head_sha }` is recorded once per round; `factory_core::state::apply`
   increments `Task::review_round` on it.
4. Every finding a reviewer returns MUST carry the frozen `head_sha` in `Finding::head_sha`. A finding citing any
   other SHA, or an approval attributed to a SHA the reviewer did not fetch, is rejected as a construction error —
   a reviewer cannot approve or file against code it did not inspect.
5. Findings are consolidated: deduplicated by `Finding::dedup_key` (§2), classified, and counted.
   `FindingsConsolidated { head_sha, blocking }` is appended; the state transition (§3) decides the round's fate.
6. If blocking findings remain, exactly **one implementer fix batch** runs against them. Its push produces a new
   head SHA (`PrUpdated`) and the next round. A round never mixes SHAs: mid-round pushes invalidate every prior
   reviewer verdict, which is why the fix batch is a single batch, not a stream.
7. Hard cap: `factory_core::state::MAX_REVIEW_ROUNDS = 3`. When `FindingsConsolidated { blocking > 0 }` arrives with
   `Task::review_round >= MAX_REVIEW_ROUNDS`, `apply` moves the task to `Escalated` (with `pre_escalation` recorded);
   the orchestrator appends `Escalated { reason: EscalationReason::LoopCap }` and posts the escalation summary
   (12A §10). There is no fourth round.

A round is closed iff `FindingsConsolidated` with `blocking == 0` was recorded for the current head SHA.
Reviewer runs that die mid-round are `RunStatus::Interrupted` (12A §5): the affected reviewer is re-dispatched
against the same frozen SHA. Re-dispatch does not start a new round and does not count against `MAX_REVIEW_ROUNDS`.

## 2. Finding classes and severities

`Finding` (`crates/factory-core/src/finding.rs`) is fully structured: `reviewer`, `head_sha`, `file`, `line`,
`severity: Severity`, `class: FindingClass`, `rationale`, `suggested_fix`. Reviewers MUST return this shape;
unstructured reviewer prose is discarded, not parsed.

- `Severity`: `Info | Minor | Major | Blocking | Security` (ordered ascending).
- `FindingClass`: `BlockingDefect | NonBlockingSuggestion | HumanQuestion | FalsePositive | Maintainability`.
  Reviewers MUST classify, not just complain. `Maintainability` is the maintainability reviewer's class (M5 P1):
  a finding of that class never blocks on class alone, exactly like the other non-`BlockingDefect` classes.

Consolidation dedupes on `Finding::dedup_key()` = `head_sha:file:class:line` — three reviewers reporting the same
defect at the same site collapse to one work item; different class or site is not a dupe.

The single mechanical rule for whether a finding keeps a round open is `Finding::blocks()`:

> `blocks()` is true iff `class == FindingClass::BlockingDefect` **or** `severity ∈ { Severity::Blocking, Severity::Security }`.

Only those three conditions keep a round open. Consequences, all code-enforced:

- `NonBlockingSuggestion` and `Maintainability`, and any `Info`/`Minor`/`Major` finding with `class != BlockingDefect`,
  never block merge; they are handed to the implementer fix batch as optional items at its discretion.
- `HumanQuestion` routes to the **human, never to the implementer**: the consolidator records `AskPending { run_id }`,
  `apply` parks the task in `TaskState::AwaitingAnswer` with `asked_from` set, and `Answered { actor }` returns it.
  A `HumanQuestion` never enters the fix batch.
- `FalsePositive` is set by the human after the fact (overriding a reviewer's class). Marked false positives feed the
  reviewer-accuracy dataset (Laya): reviewer miss rate and false-positive rate are computed from these rows, never
  from re-reviewing merged code.
- `open_blocking_findings` in `MergeReadiness` (3) is the count of findings on the current head SHA where `blocks()`
  is true and whose `FindingClass` has not since been superseded (fixed by a later round, or reclassified by the
  human to `FalsePositive`).

Outcome labels for the Laya dataset come from `OutcomeRegression` events (12A §2): whether a merged change held up
— reverted, follow-up-fixed, or CI-red on its touched files within the repo's watch window — is the label source,
never the merge itself.

## 3. `merge_ready` — the only merge predicate

`MergeReadiness::ready()` (`crates/factory-verify/src/lib.rs`) is the sole definition of merge readiness:

```
ready = plan_approved_for_head
     && ci_green_for_head
     && reviewers_approved_head
     && open_blocking_findings == 0
     && pending_security_escalations == 0
```

Every field is evaluated against the **current PR head SHA** and nothing else. `MergeReadiness` carries `head_sha`
precisely so that stale inputs are a construction error, not a silent false: each field is computed *for* that SHA
by a store query that filters on it. The predicate is re-evaluated on every `PrUpdated` and `CiCompleted` event and
on every consolidation; `MergeReady` presentation for a SHA is void the moment a newer `head_sha` exists.
`ready()` only ever says "safe to present for merge" — the human always performs the merge, and branch protection
makes an agent token physically unable to merge (11A §3).

Stale-input cases, each with its determined outcome:

| Situation | Fields | `ready()` |
| --- | --- | --- |
| CI green for SHA `x`, correctness reviewer approved `x`, security reviewer **timed out** (no verdict for `x`) | `ci_green_for_head=true`, `reviewers_approved_head=false` | **false** — a missing verdict is not an approval; the reviewer is re-dispatched for `x` (1 §1 step 3 re-dispatch), no new round |
| Two reviewers, one **approve** and one **escalate** on `x` | escalation raises `pending_security_escalations ≥ 1` (security) or leaves an open `BlockingDefect` | **false** until the human responds; the escalation blocks the PR (v0 §8), task parks in `Escalated` |
| CI was green for SHA `x`; GitHub reruns the checks against newer SHA `y`; user asks "is `x` mergeable?" | all `MergeReadiness` fields for `x` are superseded — checks are attributed to `y`; `x` is no longer the head | `x` is not mergeable-as-current; `MergeReadiness` is only ever built for the live head. A rerun against `y` neither certifies `x` nor inherits its approvals: `y` triggers a new round (§1) with a new `ReviewStarted { head_sha: y }` |
| A CI rerun against the *same* head `x` turns red after having been green | `ci_green_for_head` recomputed from the **latest** check run per required check name for `x` | latest outcome wins; green→red demotes `ready()` immediately |
| **Security reviewer unavailable** (image missing, launch failure, persistent timeouts) | `reviewers_approved_head=false` forever for every SHA | **false** — reviewer absence is `RunStatus::Interrupted` (12A §5), retried under `Usage::agent_invocations`; on exhaustion, `BudgetExhausted` → escalation. "Unavailable" never degrades to "not required" unless the human changes the repo's reviewer domains in `config/repos.toml` |
| `PlanApproved` for plan version `v`, then head moved outside declared scope | `plan_approved_for_head=false` (§4) | **false** |
| Tier 3 task, security findings posted, human was *shown* them but never acknowledged | `pending_security_escalations ≥ 1` | **false** (§5) |

Criterion satisfaction is recorded beside this predicate but never consumes
it — the orchestrator-executed evidence record is described in *Criterion
evidence record* below; `MergeReadiness` carries no criterion input.

### Criterion evidence record

Acceptance criteria are prose judged by reviewers (§1 step 3); this record
binds the machine-checkable subset to commands the orchestrator itself
executes, closing the gap without touching the predicate above.

- **Binding** — the planner may carry `criterion_checks` in its verdict
  (`factory_core::criterion::CriterionCheck`): an acceptance criterion
  copied verbatim + one deterministic command. A verdict without the field
  parses exactly as before; a malformed entry (missing `criterion`/`command`)
  fails the verdict parse like any shape error.
- **Approval coverage** — bindings render into the hash-bound plan body
  (`## Criterion checks` section, `assemble_plan_md`): approving a plan
  version approves the exact commands that run (the same carrier logic as
  the protected-path decls, §4). Zero valid entries ⇒ no section ⇒ the body
  is byte-identical to the no-checks assembly.
- **Execution** — after every deterministic gate (scope drift §4, protected
  paths 11A §3, pre-push secrets) and immediately before the push,
  `drive_implementation` runs each bound check in the repo's check sandbox
  (env allowlist, no credential, registry-only egress, `CHECK_TIMEOUT_SECS`
  argv bound) against the pre-push head — the exact SHA the push carries.
- **Record** — results store per `(task, head, criterion)`
  (`criterion_checks` table, `factory-store`): `pass`/`fail`/`error` + exit
  code + output tail + `ran_at`; latest-wins upsert, re-run on every drive
  (12A replay idempotent — an observation, not an event; no migration).
- **Binding validation** — a check whose trimmed criterion text matches no
  acceptance criterion, or whose command is empty/multi-line, is dropped
  with a warning: the body keeps the approved words; the execution side
  judges binding (the visuals-claims pattern).
- **Consumers** — reviewer prompts render the record for the exact SHA
  under review; a declared-but-unrecorded check renders an explicit "no
  orchestrator record for this SHA" line (blindness is announced, never
  dressed as satisfaction). `factory status` prints the per-head summary.
- **`merge_ready` does not consume this record in this slice.** Gating merge
  on criterion satisfaction is a deferred human policy decision (what does
  satisfaction mean for prose criteria without commands?). Failing or
  unbound checks change no state: no escalation, no push refusal, no
  fix-batch feeding — instrument, not gate (§4 M6 P2 precedent).

## 4. Scope drift

The approved plan is `PlanVersion { id, task_id, hash, body_markdown, tier, scope_paths, protected_path_decls,
acceptance_criteria }` and the human approval `PlanApproval { plan_version_id, hash, actor, at }` binds to
`(id, hash)`. Approval is valid only while the implementation stays inside `scope_paths`.

Deterministic check, no agent judgment involved: after every push, `factory-verify` extracts the touched paths from
`git diff --name-only base...head` and computes `factory_core::plan::scope_drift(&scope_paths, &touched)` (segment
globs: `*` within a path segment, `**` across segments; trailing `/` = prefix). A non-empty result is a material
deviation.

Rule, always and with no exceptions:

- Non-empty drift → append `ScopeDriftDetected { paths }`; `apply` moves `Implementing → AwaitingPlanApproval`,
  revoking the approval binding. The task returns to `AwaitingPlanApproval` **for the delta**: the planner emits a
  new `PlanVersion` (v+1) covering the drifted paths plus the remainder; the human approves that version (fresh hash
  binding) and implementation resumes in the same worktree. `ChangesRequested` on the delta returns to `Planning`.
- The orchestrator never "auto-approves" drift, no reviewer vote can waive it, and repeated drift is bounded only by
  task budgets; a drift loop the human refuses to approve ends in `PlanRejected → Rejected` or an escalation with
  `EscalationReason::ScopeDriftUnresolved`.
- **Tier 3 emphasis:** if any drifted path is a protected path (`config/repos.toml`, exported to the per-task policy
  file outside the worktree — 11A §3/§8), the delta plan is forced to `RiskTier::Tier3` regardless of its content,
  must list the paths in `protected_path_decls`, and requires the full Tier 3 gate: full plan with explicit rollback,
  all reviewers, mandatory human look at security findings (§5), human merge after reading the diff. Agents cannot
  approve protected-path changes.
- **The drift rate is an instrument, not a second gate (M6 P2).** The bullet above is the only drift mechanism that
  moves a task: a drifted task re-enters `AwaitingPlanApproval` by itself, so nothing here may gate on an *aggregate*
  rate — a board-level number must not park a task that did nothing wrong. The aggregate is informational and appears
  at the two points where scope is decided, both keyed to one predicate (`RepoConfig::drift_warns`) and one registry
  field (`drift_warn_threshold`, default `DEFAULT_DRIFT_WARN_THRESHOLD` = 0.4): `factory approve` prints the repo's
  rate as the approval is typed, and the implementer prompt gains a scope-discipline block naming the measured rate
  and the paths it may touch; both say where the threshold came from — `config/repos.toml` when the repo declares it,
  "the built-in default" when it does not, so a reader is never sent to edit a line that is not there. Both count over
  **all recorded tasks** (`drift_stats` is a lifetime denominator, not a window), and the prompt says so in words so the
  number is not read as "recently". Neither print can change a state, a launch, or a verdict: the approve voice reads
  the registry *advisory* through the same path resolver the commands use (`registry_path`, so the annotation can never
  name a different file than the approve read), an unreadable or unparseable registry removes the rate line and prints
  `drift-warn: no rate — registry unparseable|unreadable at <path>` instead — blindness is announced, never dressed as
  health — while a machine with no registry configured at all and no knob naming one stays silent, because there is
  genuinely no threshold to compare against. The exit instrument is the
  review's human-readable target — **below 30% of tasks drifting** — and the 0.4 warn line sits above it deliberately:
  it marks "act on it now", while 30% marks "the loop is healthy". The measurement is `Store::drift_stats` (tasks with
  ≥ 1 `ScopeDriftDetected` ÷ all tasks in the repo), reported by `factory status`.

## 5. Security escalation and Tier 3 acknowledgment

`factory-verify` raises a security escalation (deterministic checks pre-PR plus the CI re-check job — 11A §7) on any of
the v0 §8 triggers:

- any high-severity review finding (`Severity::Blocking` or `Severity::Security`);
- a secret detected in the diff (pattern scan over the exported secret inventory from `.env.example`-equivalent registry);
- a new dependency with install scripts (lockfile/manifest diff, e.g. a new build script under Cargo);
- new network egress introduced by the change;
- auth or crypto code changes;
- any protected path touched (§4).

Each trigger appends `Escalated { reason: EscalationReason::SecurityFinding }` (from `Implementing`/`ChecksAndReview`)
or increments `pending_security_escalations` while a review round is live, and posts the finding plus options to the
human. The PR is blocked until the human responds.

**Tier 3 acknowledgment rule:** for `RiskTier::Tier3` plans, being *shown* security findings satisfies nothing. A
human MUST **explicitly ACKNOWLEDGE each security finding** — an acknowledgment row (actor + timestamp + finding
identity) written by the CLI to the store — before `pending_security_escalations` may drop. No agent action, no
passage of time, no reviewer verdict, and no later commit zeroes the counter; only the acknowledgment row does.
This is the Tier 3 row of the v0 §9 table ("mandatory human look at the security findings") turned into a
predicate input: `ready()` with `pending_security_escalations == 0` is the machine's proof that the human actually
acknowledged, not merely that the finding was displayed.

## 6. Risk tiers: who may raise, who may lower

`RiskTier` (`crates/factory-core/src/tier.rs`): `Tier1` (easily reversible: copy, styling, docs, tests),
`Tier2` (normal: features, refactors), `Tier3` (hard to reverse: schema/migrations, auth, payments, infra/CI,
data deletion, protected paths).

- The **planner assigns** the tier on `PlanGenerated { plan_version_id, hash, tier }`.
- A **reviewer may RAISE** it (its structured output carries a tier-raise request; the orchestrator stores the new
  tier on the next plan version). A raise takes effect immediately.
- **Only a human may lower it.** Enforcement is in code, not prompt: the store's plan-version writer MUST reject any
  version with `tier` lower than the highest tier ever recorded for the task unless the requesting `actor` is the
  configured human. A rejected attempt is recorded and surfaced in `factory status`; it never silently applies.
- Touching a protected path forces `Tier3` (§4) — even the human cannot run a Tier-1-tier review over protected paths.

Tier gates (v0 §9, mechanically checked per §3/§5): Tier 1 = deterministic checks + one agent reviewer;
Tier 2 = full plan + all reviewers; Tier 3 = full plan with explicit rollback + all reviewers + §5 acknowledgment +
human merge after reading the diff. The reviewer set per repo is registry data (`config/repos.toml`); the reviewer
domains are `correctness` | `security` | `maintainability` | `user-testing` (M5 P1: the maintainability reviewer
joins the set; P1.3: the user-testing validator joins as a registry opt-in per entry — discordmod first — builds
the app at the frozen head and drives its real interface without reading source, and the §3 unavailable-reviewer
semantics apply to it like every other domain: a missing verdict is not an approval). Tier 1 runs only the
registry's first domain, Tier 2/3 run all of them); `required` means "must have approved this exact SHA"
inside `reviewers_approved_head`.

## 7. Human comments in the round budget

Human review comments on the PR are treated as top priority by the implementer and count toward the round budget
(they re-open verification against a new SHA like any `PrUpdated`) unless the human explicitly marks them as new
scope, which routes through the plan-approval path (§4) instead. A human comment never silently resets
`Task::review_round`.
