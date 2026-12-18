<!-- factory task 52 · plan-hash 3f6607b1c3e5693fa0e1a26038bb6ece660e13b598adc1195f4569f27cd9f4ad · tier Tier2 -->

# Formalize reviewer rubric as per-failure-mode entries

## Plan

# Plan — Formalize the reviewer rubric as per-failure-mode entries (gap G5)

## Context

Gap G5 (`research/ai-evals-course-gap-report-2026-12-14.md`, M3): against the course's six-part rubric entry (name, one-sentence observable definition, PASS/FAIL, edge-case rules, ≥2 examples per label incl. borderline, ignore-list, version + changelog), the factory has definitions in prose only, PASS/FAIL approximated by `approve/changes/escalate` + `Finding::blocks()`, a partial ignore-list (prompt ground rules), no worked borderline examples, and no per-criterion versions. This task adds the judgment layer where reviewers actually read it, without duplicating the mechanical contract.

Trilium context applied: `notes/factory/m3-contract.md` (review-round wiring; `consolidate()` semantics) and `notes/factory/handoffs/m5-next-2026-12-03.md` (review artifacts live in `docs/m5-review-round*-*.md`).

## Why review-guide/ is the only workable home

- Reviewer containers mount `review-guide/` read-only at `/review-guide` (`crates/factory-orchestrator/src/flow.rs:784-790` `review_guide_mount`, default `/home/factory/factory/review-guide`; pushed into reviewer specs at `crates/factory-orchestrator/src/review.rs:1571`). The spawn constraint at `review.rs:1621` already says: 'the review guide is mounted read-only at `/review-guide`; apply its README path map and name the docs applied'.
- `prompts/` is NOT mounted in task containers — the orchestrator reads prompt files at dispatch time. A rubric body in `prompts/` would be invisible to reviewers without an orchestrator change (protected: `crates/factory-orchestrator/**`) — out of scope.
- Precedent: `review-guide/maintainability.md` is already a cross-cutting guide matching every path. The rubric joins it as a second cross-cutting doc.
- `prompts/` + `review-guide/` are explicitly task-changeable for self-modification (13A §6; confirmed absent from the factory entry's `protected_paths` in `config/repos.toml`). No `Protected paths:` marker needed.

## Design

```mermaid
graph LR
  A[prompts/correctness.md] -->|classify-section pointer| R[review-guide/rubric.md — R1..R7, v1.0 + changelog]
  B[prompts/security.md] --> R
  C[prompts/maintainability.md] --> R
  D[review-guide/README.md path map] -->|cross-cutting row| R
  R -.->|cites, never restates| S[docs/specs/8A §2 + factory-core::finding — mechanical contract]
  R -->|mounted at /review-guide| V[reviewer containers — zero code change]
```

1. **One authoritative file**: `review-guide/rubric.md` (new). Cross-cutting, like `review-guide/maintainability.md`.
2. **Seven entries** — one per `FindingClass` in 8A §2 plus two for the severity side:
   - R1 `blocking_defect` · R2 `non_blocking_suggestion` · R3 `human_question` · R4 `false_positive` · R5 `maintainability` (the five `FindingClass` values, `crates/factory-core/src/finding.rs:34-46`)
   - R6 severity ladder (`info < minor < major < blocking < security` — how to pick; the gate's input half)
   - R7 the `blocks()` gate (8A §2:53-55 — the only rule that keeps a round open; its edge surface: dedup key includes class, supersession vs reclassification, stale-SHA construction errors, unstructured prose discarded, `human_question`+`security` routing per `factory-verify` `consolidate()` at `lib.rs:61-90`, `MAX_REVIEW_ROUNDS = 3` cap)
3. **PASS/FAIL semantics**: PASS = the label is earned on this candidate finding (file it this way); FAIL = not earned (reclassify or drop). This makes each entry a pre-filing self-check for reviewers ('Classify, do not complain' made operational) and a labeling standard for future human-alignment work (G2) — versions stable for pinning (G6, separate gap).
4. **Six parts per entry, in order**: definition (one sentence, observable) · PASS criteria · FAIL criteria · edge-case rules · examples (≥2 PASS + ≥2 FAIL, ≥1 borderline per entry, every example citing a real in-repo source) · ignore-list. Plus per-entry `version: 1.0` (major.minor; bump rule stated in the file header: major = definition/PASS-FAIL change, minor = edge/example addition; one changelog row per bump).
5. **Version + changelog**: file header carries `Rubric version: 1.0` (future pin anchor); a changelog table at the file end keyed by entry id (date · entry · version · change). Initial row: 2026-12-15, R1–R7 at 1.0, 'initial formalization from gap G5; examples drawn from m4/m5/m6 review rounds, m5-exit-runs, laya tasks 4/5/9'.
6. **Non-duplication rule** (task constraint): the rubric cites 8A §2 and `factory-core::finding` for the mechanical contract and carries judgment only. The one-line `blocks()` expression appears exactly once, in R7, as a quoted reference; enums, routing, and supersession are cited by section, never restated. No edits under `crates/factory-agent/**`, `crates/factory-core/**`, `docs/specs/**` (protected anyway).
7. **Wiring = pointers, no content duplication**:
   - `review-guide/README.md`: path-map row — `| finding-classification rubric | rubric.md | every finding — class + severity selection (all reviewers; cross-cutting, not an area doc) |` — plus a note under the table that `no area doc matched` still refers to the area rows only, plus an ownership bullet: rubric owns the judgment layer (what earns a label, examples, edge rules, ignore-lists, versions); 8A §2 + `factory-core::finding` own the mechanical contract; the security trigger list stays in 8A §5 + `prompts/security.md`.
   - `prompts/correctness.md`, `prompts/security.md`, `prompts/maintainability.md`: one sentence each in the 'Classify, do not complain' section — the judgment layer for every class and severity is `/review-guide/rubric.md`: apply the entry for the label you are picking (definition, PASS/FAIL, edge rules, ignore-list) and name the entries applied in `summary`. security.md's line adds that the trigger list stays in 8A §5.
   - `prompts/README.md`: one sentence in the ownership split — 'the class/severity judgment layer (definitions, PASS/FAIL, edge rules, examples, ignore-lists, versions) is `review-guide/rubric.md`, mounted at `/review-guide` for every reviewer run.'
   - Prompt ground rules ('never inflate `blocking` to be safe', 'crying wolf spends the gate's credibility') stay in the prompts — role behavior; rubric ignore-lists are label-scoped. No overlap, no duplication.

## Entry content spec (example assignments — all real, all verified in-repo)

**R1 `blocking_defect`** — PASS: diff ships a break of a behavior the plan or repo contract promises (wrong result, broken invariant, stalled pipeline), fixable by the implementer, round must stay open. FAIL: preference/taste/style, hardening, doc drift the plan scoped out, debt the diff neither touches nor worsens, anything needing a human decision, out-of-plan scope (→ drift/plan path, 8A §4).
- PASS examples: m5-round1 #6 regulator latch trips on every rejected append (`worker.rs:2196` — benign human race stalls claiming daemon-wide; 12A interrupt≠failed contract; round-2 confirmed the fix). m4-round2 #1 factory merge guard non-functional in its dominant states (`review.rs` is_factory arm vs `state.rs` — a mechanical guarantee that never fires, packet rewritten every tick). m4-findings #4 PR body breaks out of the recheck heredoc (`.github/workflows/recheck.yml` — agent-shaped PR text executes as shell in the judge job; also security).
- FAIL examples (borderline): m5-round1 #9 budget caps retouched without a Decisions-log entry — looks like a contract violation ('budget-cap numbers are not touched this milestone') but the cap change was legitimate recalibration; the finding is about the record → minor/non_blocking. m5-round1 #13 `compose.yaml:101` sleep 86400 vs comments saying weekly — doc disagreement, no shipped break → minor.

**R2 `non_blocking_suggestion`** — PASS: real, observable, in-scope-or-made-load-bearing-by-the-diff improvement; round merges through unfixed; no human decision needed. FAIL: must-fix (→R1), human decision (→R3), complaint without named evidence (maintainability guide evidence format), untouched pre-existing debt.
- PASS examples: laya task 4 `floorplan/README.md:31` stale route count — 'the implementer correctly did not touch it … worth syncing in a follow-up' (correctness approved the round with it open). laya task 9 `AGENT.MD:105` commit-identity lowercase — 'Metadata-only, behaviorally inert, and history is already pushed, so it cannot block merge'. laya task 9 `backend/src/config.rs:384` `admin_cookie_secure` default false — 'documented and env-driven, so not a defect'.
- FAIL examples (borderline): laya task 5 `auth.rs:42` secret-shaped literal — dead synthetic code suggests low severity, but a security trigger fired with a human disposition question → R3, not a suggestion. m5-round1 #3 deploy verify probes a different systemd unit than the self driver arms (`SELF_UNIT = "factory"` vs `UNIT = "factory-daemon.service"`) — looks like a constant rename, but the mismatch breaks the self-verify lane and each side's tests pin its own spelling → blocking.

**R3 `human_question`** — PASS: disposition only the human can make (risk acceptance, scope, protected-path gate); self-contained in `rationale`; never enters the fix batch (8A §2:61-63). FAIL: plan or repo already answers it; implementer-fixable; complaint dressed as a question.
- Edge rules: a `human_question` can still block — severity `security`/`blocking` + this class → `blocks()` true, counted in `blocking`, carried in `questions`, never `suggestions` (`factory-verify` `consolidate()` doc + code, `lib.rs:61-90`). A `major` human_question does NOT block (m5-exit-runs: correctness reviewer approved with a major/human_question open). Never use it to dodge a decision the plan authorizes (prompt: 'Prefer changes + findings when the defect is real but describable').
- PASS examples: laya task 5 — FALLBACK_ADMIN_TOKEN: 'Is a fixed, publicly readable fallback admin credential acceptable, or must boot fail-closed?' (risk acceptance; severity security). laya task 9 — comment-only protected-path touch: 'The delta itself is benign … but a protected-path disposition is a human gate decision, not mine to clear' (borderline: trivially safe diff still routes to the human). m5-exit-runs — PR BASE (master) predates the factory-deploy crate the README section documents: scope/rebase decision, 'exactly right'.
- FAIL examples (borderline): 'should budget caps be retouched?' when the plan's Decisions-log ritual already prescribes recording it (m5-round1 #9) — process answers it. m6-round1 #4 — P2's approve-voice signal names an event that cannot exist at approve time (`OutcomeRegression` legal only as Merged self-transition); the state machine answers what the honest signal is (`drift_stats`) → plan defect, not a question.

**R4 `false_positive`** — PASS (human-applied): the finding's observable claim is false at the frozen SHA; row reclassified (`reclassified_by`), drops from `open_blocking_count`, feeds the reviewer-accuracy dataset (8A §2:64-66; `factory finding <id> false-positive` CLI). FAIL: severity/class disagreement without a false claim (re-pick the label); 'fixed in a later round' (superseded ≠ reclassified — the row stays for accuracy stats, 8A §2:67-69); findings on stale SHAs (never entered consolidation, 8A §1.4).
- Edge rules: reviewers MUST NOT self-file it (all three prompts). A mechanical trigger firing on a synthetic value: trigger behavior stays correct; the finding's exposure claim may be false → human reclassifies.
- PASS examples: grounded in laya task 5's SampleToken finding (the real finding whose claim a human would plausibly reclassify as sample/dead-code) + the line-drift shape (rationale cites a line whose content contradicts it at head). **Honesty note (in the entry)**: zero reclassified rows exist in any export today (verified: 0 hits for `reclassif`/`false_positive` in `eval/laya-x.jsonl`); these are shapes drawn from real findings, not observed reclassifications.
- FAIL examples: m5-round1 #7 fixture drift — 'I think it's unimportant' is severity disagreement, claim is true → reclassifying hides a true finding from accuracy stats. laya task 9 commit-identity suggestion — already merged through; indifference is not a reclassification.

**R5 `maintainability`** — PASS: diff works, checks green, repo measurably harder to change — named duplicate, dead weight, unexercised knob, test asserting nothing (scoring guide criteria 1–6, `review-guide/maintainability.md`); damage introduced or worsened by this diff. FAIL: behavior bugs (correctness), attack surface (security) — 'filing one here is a scope violation, not a bonus'; preference without evidence; debt outside the diff.
- Edge rules: class never blocks alone (8A §2:47-48); it blocks only via severity `blocking`/`security` (scoring guide 'Severity': actively-damaging → blocking tier; preference → `non_blocking_suggestion`). Dedup key includes class: same site filed under two classes = two rows (8A §2:50-51).
- PASS examples: m5-round1 #5 rollback remnants 'dead-by-design' kept with no caller ('Wire self rollback, or delete the unreachable remnants' — scoring guide criterion 2). m5-round1 #10 `max_parallel_tasks = 0` silently starves claiming, 'unlike siblings where 0 = documented opt-out' (borderline: looks like a starvation defect; the fix is 'Reject 0 or document it' — semantics decision).
- FAIL examples: m4-findings #1 egress fail-open during chain rebuild — a behavior/security defect; filing it as maintainability ('the firewall code is hard to follow') is the scope violation the guide names. 'Could be cleaner' with no named duplicate/caller/convention — complaint, not finding (guide evidence format).

**R6 severity ladder** — per-level observable criteria + one real example each: `security` — 8A §5 trigger fired or an exploitable breach (laya task 5 secret-shaped literal; m4-findings #4 heredoc RCE). `blocking` — ships a break of a mechanical contract on merge (m4-round2 #1 merge guard; m5-round1 #6 regulator latch). `major` — real defect degrading a real artifact/contract, not by itself a merge-stopper or fixable with an honest recorded deviation (m5-round1 #1 judge digest reads wrong nesting — 'the milestone's scored artifact is degraded'; #3 wrong systemd unit). `minor` — drift/footgun/hygiene, no shipped break (laya task 4 stale count; laya task 9 commit identity; m5-round1 #7 fixture drift). `info` — awareness-only; defined by rule (no info-severity finding survives in current history; stated honestly).
- Edge rules: severity and class are orthogonal — `blocks()` reads both; never inflate 'to be safe' (correctness prompt) nor soften a fired trigger (security prompt); never downgrade to dodge the round budget; `security` severity also feeds the escalation gate (8A §5) — only human acknowledgment clears it.

**R7 the `blocks()` gate** — PASS = the finding keeps the round open: `class == blocking_defect` OR `severity ∈ {blocking, security}` (quoted once, citing 8A §2:53-55 + `finding.rs:58-61`). FAIL = it does not.
- Edge rules: dedup `head_sha:file:class:line` — class is part of the key, same site + different class = two work items; `human_question`+security/blocking counted in `blocking`, carried in `questions`, never `suggestions`; supersession — fixed-in-later-round and human-reclassified-to-false_positive both drop a row from `open_blocking_findings` (distinct paths, 8A §2:67-69); stale-SHA findings never reach the gate (construction error, 8A §1.4); unstructured prose discarded, not parsed (8A §2:42-43); a round with zero blocks() closes even with open questions — AskPending parks the task by a different mechanism; `MAX_REVIEW_ROUNDS = 3` caps repeated blocking rounds → Escalated (LoopCap, 8A §1.7).
- PASS examples: laya task 5 security/human_question (blocks + routes to human — security verdict `approved: false`). m4-round2 #1 blocking_defect (merge guard).
- FAIL examples: laya task 4 minor/non_blocking (correctness `approved: true` with the finding open — round closed, item rides the fix batch at discretion). m5-exit-runs major/human_question (reviewer approved; `major` ∉ {blocking, security} — gate says no, routing still reaches the human).

## Files to touch

| File | Change |
| --- | --- |
| `review-guide/rubric.md` | NEW — header (rubric version, how to use, contract-relationship, board-era mapping assumption), entries R1–R7, changelog table |
| `review-guide/README.md` | path-map row + cross-cutting note + ownership bullet |
| `prompts/correctness.md` | one line in 'Classify, do not complain' |
| `prompts/security.md` | one line in 'Classify, do not complain' (+ trigger-list clause) |
| `prompts/maintainability.md` | one line in 'Classify, do not complain' |
| `prompts/README.md` | one sentence in the ownership split |

## Not touched (scope guard)

`docs/specs/**` (protected; 8A stays the mechanical contract), all `crates/**` (protected incl. factory-agent/factory-core/orchestrator), `scripts/**`, `eval/**`, `config/repos.toml`, `compose.yaml`, `Makefile`, `Dockerfile`. No judge/eval changes (G6/G7 are separate gaps); the rubric's entry ids + versions are the stable anchor they will pin.

## Verification

1. Structure: 7 entries present; each has all six parts + `version`; changelog table + file-header version present.
2. Citations: every example names a real source (doc path + finding number, or laya task id + file:line); spot-check ≥3 citations against the cited files.
3. Non-duplication: `git diff --stat` shows only the 6 files; no verbatim 8A §2 prose in the rubric beyond the single quoted `blocks()` line; nothing under `crates/`, `docs/specs/`, `scripts/` changed.
4. Wiring: grep the rubric reference in `review-guide/README.md`, the three reviewer prompts, `prompts/README.md`; path-map row matches the README table format.
5. No code path changes → no cargo gate required; keep the tree free of stray untracked files (the self-driver dirty-check counts them). CI `policy-recheck` passes — no protected paths touched, no `Protected paths:` marker needed.
6. Post-merge liveness (optional): the next review round's reviewer `summary` names rubric entries applied — evidence the wiring is live.

## Assumptions

1. One `review-guide/rubric.md` (not per-class files): the classes are a shared vocabulary across three reviewers; one file keeps versioning/changelog in one place and follows the existing cross-cutting pattern (`maintainability.md`). Per-entry versions give the per-criterion granularity the gap report asks for.
2. The gap table's 'version+line changelog' is read as per-entry (per-line) changelog rows keyed by entry id; the task prompt's 'a version number with changelog' is satisfied by per-entry versions + the changelog table.
3. PASS/FAIL = label-earned judgment on a candidate finding (not diff-quality judgment) — consistent with 'Classify, do not complain' and with future G2 alignment use.
4. Board-era MAJOR/MINOR headings in the m4/m5/m6 review docs ≈ severity major/minor in the Rust enum (blockingness was a class question in the new vocabulary); the mapping is stated in the rubric preamble and examples are cited as shapes.
5. R4 examples are shapes grounded in real findings because zero reclassification rows exist yet — stated in the entry.
6. Rubric starts at version 1.0; file version bumps with any entry bump.

## Acceptance criteria

1. `review-guide/rubric.md` contains 7 entries (5 classes + severity ladder + blocks() gate), each with: one-sentence observable definition, PASS criteria, FAIL criteria, edge-case rules, ≥2 PASS and ≥2 FAIL examples (≥1 borderline per entry), an ignore-list, and a per-entry version.
2. Every example cites a real in-repo finding source (review-round doc + finding number, laya task + file:line, or exit-run section); ≥3 citations verified against the cited file.
3. Changelog section + file-level rubric version present; initial 1.0 row dated 2026-12-15.
4. `review-guide/README.md` path map carries the rubric row + cross-cutting note; ownership text distinguishes rubric (judgment layer) from 8A §2 (mechanical contract).
5. Each of `prompts/{correctness,security,maintainability}.md` references the rubric in its classify section; `prompts/README.md` records the ownership sentence.
6. The diff touches only `review-guide/**` and `prompts/**`; `crates/`, `docs/specs/`, `scripts/`, `eval/`, `config/` unchanged.
7. The rubric contains no verbatim restatement of 8A §2 authoritative text beyond the single quoted `blocks()` line in R7.

## Scope

- `review-guide/**`
- `prompts/**`

## Protected paths declared

- none

## Acceptance criteria

- review-guide/rubric.md contains 7 entries (R1 blocking_defect, R2 non_blocking_suggestion, R3 human_question, R4 false_positive, R5 maintainability, R6 severity ladder, R7 blocks() gate), each with a one-sentence observable definition, PASS criteria, FAIL criteria, edge-case rules, >=2 PASS and >=2 FAIL examples (>=1 borderline per entry), an ignore-list, and a per-entry version number
- Every rubric example cites a real in-repo finding source (docs/m4-m6 review-round docs with finding numbers, docs/m5-exit-runs.md, or eval/laya-x.jsonl task ids with file:line); >=3 citations verified against the cited files
- A changelog table keyed by entry id and a file-level rubric version (1.0, dated 2026-12-15) are present in review-guide/rubric.md
- review-guide/README.md path map carries the rubric row plus the cross-cutting note (no-area-doc-matched still refers to area rows) and an ownership bullet separating judgment layer (rubric) from mechanical contract (8A §2 + factory-core::finding)
- prompts/correctness.md, prompts/security.md, and prompts/maintainability.md each reference /review-guide/rubric.md in their 'Classify, do not complain' section; prompts/README.md records the ownership sentence in its split
- The diff touches only review-guide/** and prompts/**; nothing under crates/, docs/specs/, scripts/, eval/, or config/ changes
- The rubric restates no 8A §2 authoritative text beyond the single quoted blocks() line in R7; crates/factory-agent and docs/specs/8A are unmodified

