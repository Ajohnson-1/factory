<!-- factory task 45 · plan-hash 6fa10b59df34d985764b7c218a83c0967478bc556a4c9b9c5d092e8561d14c9e · tier Tier3 -->

# judge: keep outcome labels out of the judge input (G1)

## Plan

# Fix G1 — judge label leakage in `scripts/judge_openjev.py`

## Context

Gap report `research/ai-evals-course-gap-report-2026-12-14.md` (G1, P0): the OpenJev judge grades with its own answer key in the prompt. Three leak surfaces, all in `scripts/judge_openjev.py`:

1. `build_digest` (lines 210–211) injects `final_state` (= record `state`: Merged/Escalated/…) and `outcome_regressions` (the ground-truth label) into the judge input.
2. `QUESTIONS["regression_risk"].instructions` (lines 119–122) tells the model `outcome_regressions … is the ground-truth label`.
3. The module docstring (lines 8–10) documents the leak as the design.

The gap report's fix directive: "Score two digests: with/without label fields; report delta. Remove label from judge input; keep it as the evaluation target only." The fixed-instruction design (`RUBRIC_INSTRUCTIONS` + frozen `QUESTIONS`, "never reword casually") and the post-hoc-weights design (weights applied after runs, never inside them) stay intact — this PR is one deliberate, approved instrument rewording plus field removal.

Verified facts backing the plan (2026-12-14):
- Endpoint `http://192.168.0.126:8088/v1` is reachable from the task environment; auth works with `FACTORY_LLM_API_KEY` from `/work/.env` (401 without it); model `OpenJev-Flash-9B-MLX` is served. `resolve_api_key` reads `OPENJEV_API_KEY` first, so runs need `OPENJEV_API_KEY` exported (there is no `/opt/discordmod/.env` in this environment).
- `eval/laya-x.jsonl`: 10 records; only task 7 has non-empty `outcome_regressions` (1 entry); states include Merged ×3, Escalated ×3, Received, AwaitingMerge, Planning — exactly the rows where `final_state` could drive scores.
- `scripts/run_eval.py` imports only `resolve_api_key` from the judge module and has its own `SERVER_INSTRUCTIONS`/probe questions — untouched by this change.
- No code parses `eval/judge-report-*.tsv`; `.gitignore:22` ignores new reports (none are git-tracked) → the comparison is a PR-body artifact, not a committed file.
- Factory registry protects `scripts/**` (`config/repos.toml` factory entry) → PR body needs the `Protected paths:` marker with `scripts/**` (check_pr_policy.py discipline).

## Design

```mermaid
flowchart LR
  subgraph export["eval/laya-x.jsonl record"]
    ev[evidence: events, findings, verdicts, escalations, plan_versions, runs, prompt, tier]
    lab["labels: state, outcome_regressions[]"]
  end
  ev --> D[build_digest]
  D --> P["systemone payload (judge input)"]
  P --> J[OpenJev decision model]
  J --> R["TSV report row (+ state column, scores, rationale)"]
  lab -.->|"stays OUT of judge input"| X[/excluded/]
  lab -->|"evaluation target"| R
  lab -->|"labels for PR comparison + future G2 alignment"| C[with/without delta analysis]
```

**Judge input loses both label fields; the report output and the dataset keep them as evaluation targets.** No TSV schema change (see Assumption 1).

### Changes to `scripts/judge_openjev.py` (only file modified)

1. **`build_digest`** — drop the two keys:
   - delete `"final_state": record.get("state")` and `"outcome_regressions": record.get("outcome_regressions") or []`.
   - docstring becomes: `"""Fixed record digest: one per task; weights NEVER appear here, and neither do the outcome labels (state, outcome_regressions) — they are the evaluation target (gap G1), never judge input."""`
   - everything else stays: task_id, repo, prompt, tier, drift/escalation counts (the `event_payload` envelope-unwrap fix from M5 round-1 is what makes these counts real evidence once the labels are gone), escalation_count, findings_by_severity, verdicts_summary, plan_version_count, run_count.

2. **`QUESTIONS["regression_risk"].instructions`** — remove the ground-truth wording, no replacement guidance (`RUBRIC_INSTRUCTIONS` already grounds every answer in "the record's own evidence"):
   ```python
   "regression_risk": {
       "type": "score",
       "instructions": "How much did the shipped result regress behavior?",
       "criteria": RISK_CRITERIA,
   },
   ```
   `RISK_CRITERIA` (no regressions observed → complete regression) already carries the grading signal.

3. **Module docstring (lines 8–11)** — rewrite the judge-input description: digest = prompt, tier, event counts, findings/verdicts summaries, plan/run counts; add one sentence that the outcome labels (`state`, `outcome_regressions[]`) stay out of the judge input as evaluation targets (gap G1, 2026-12-14), with `state` appearing in the report TSV only. Line 6's export-key listing stays (it documents the input file, which legitimately still carries the labels).

4. **Extract `build_payload(model, digest)`** (pure function returning the exact systemone payload dict currently built inline in `evaluate_record`, lines 354–362); `evaluate_record` calls it, then POSTs — behavior identical. This gives the tests the exact wire format without mocking HTTP.

### Unchanged on purpose (fixed-instrument discipline)

- `RUBRIC_INSTRUCTIONS`, `QUALITY_CRITERIA`, `PLAN_CRITERIA`, `RISK_CRITERIA`, `VERDICT_CRITERIA`, `SCORE_FIELDS`, `TSV_COLUMNS`.
- `quality` question wording "How well does the final state fulfill the task prompt?" — natural-language evidence question, not a field reference; only the `regression_risk` ground-truth wording was in G1 scope. Consequence noted in the PR: quality is now judged from process evidence only.
- `verdicts_summary` / `findings_by_severity` / `escalation_count` stay in the digest — process evidence, not outcome labels (gap report scoped G1 to the two fields).
- `--post-hoc` / `--weights` / `rank_score` flow — untouched; the tests pin that weights never enter the payload.
- `scripts/run_eval.py`, export side (`crates/factory-cli` still emits `outcome_regressions` — required, it's the label source), CI/Makefile (protected, not requested).

## New test file: `scripts/test_judge_openjev.py`

Stdlib unittest only, no pytest (repo convention per `scripts/test_check_pr_policy.py`), importlib load of `judge_openjev.py` from the same directory, run with `python3 scripts/test_judge_openjev.py`. Fixture: a synthetic record shaped like an export line with `state="Merged"`, a non-empty `outcome_regressions` whose summary carries a unique marker token (`G1-LEAK-MARKER`), plus one scope_drift and one escalation event.

Tests:
1. `test_digest_carries_no_label_fields` — `build_digest(RECORD)` has neither `outcome_regressions` nor `final_state` keys; the evidence keys are all still present; drift/escalation counts compute (1/1) so the digest still does its job.
2. `test_judge_payload_has_no_label_signals` — `json.dumps(build_payload("m", build_digest(RECORD)))` contains neither field name, nor the marker token, nor the state value `"Merged"`, nor `"ground-truth"`/`"ground truth"` (case-insensitive), nor `"rank_score"`/weights keys (post-hoc design pin).
3. `test_regression_risk_instruction_has_no_ground_truth_wording` — instructions contain neither `outcome_regressions` nor ground-truth wording; type `score`; criteria is `RISK_CRITERIA`; all four questions present with types score/score/score/choice and 5/5/5/3 criteria lengths (instrument shape pin).
4. `test_report_output_keeps_state_target` — `"state" in TSV_COLUMNS` (final_state survives as the report-side evaluation target).
5. `test_digest_never_sees_weights` — payload serialization contains no `weights`/`post_hoc` tokens (cheap pin of the post-hoc contract while we're in the file).

**Failing-then-green** (AGENTS.md §5 discipline): run the new suite against the UNFIXED judge first — tests 1–3 must fail red; then apply the fix and confirm green. Record both runs in the PR.

## Live with-label vs without-label comparison (PR-body artifact)

Protocol (endpoint facts verified 2026-12-14, see Context):

1. **Baseline BEFORE editing** (worktree starts clean at master): `OPENJEV_API_KEY="$(sed -n 's/^FACTORY_LLM_API_KEY=//p' /work/.env)" python3 scripts/judge_openjev.py eval/laya-x.jsonl` → save the TSV path (auto-written to `eval/judge-report-<stamp>.tsv`, gitignored — keep the file for the analysis, do not commit). This is the with-label run: pre-fix digest carries `final_state` + `outcome_regressions` and the ground-truth wording.
2. Apply the fix, rerun the identical command → without-label run. Same endpoint, same model, minutes apart (paired same-day run beats reusing the 2026-12-08 report; that report remains a qualitative cross-check — it matches laya-x.jsonl task ids/states).
3. Compare per task: `quality`, `plan_accuracy`, `regression_risk` deltas, verdict flips, confidence shifts. Call out task 7 (only non-empty `outcome_regressions` — does `regression_risk` fall now the label is gone?) and the Merged/Escalated rows (quality previously partly read off `final_state`). Report mean |Δ| per field and flip count in a compact table:

   | task | state (label) | out_reg | quality pre→post | plan_acc pre→post | reg_risk pre→post | verdict pre→post |

4. Document table + deltas + endpoint/model/UTC date in the **PR body** (orchestrator pastes the implementer's comparison into the body). Honest caveat line: n=10, one run per side, decision model may be nondeterministic — this measures leakage direction, not judge alignment (G2 stays open).

Fallback if the endpoint is unreachable/unauthenticated at implementation time: state the blocker in the PR body and use the committed-era 2026-12-08 report numbers (7/10 verdicts `bad`, Merged tasks quality ≈7.7) as the qualitative with-label baseline; do not fake a run.

## Verification

- `python3 scripts/test_judge_openjev.py` → exit 0 (and red-first evidence recorded).
- `python3 scripts/test_check_pr_policy.py` → still exit 0 (no collateral).
- `python3 -m py_compile scripts/judge_openjev.py scripts/run_eval.py` → clean; `python3 -c "import sys; sys.path.insert(0, 'scripts'); import judge_openjev, run_eval"` → clean (run_eval import path intact).
- Both live judge runs complete 10/10 rows (fail-soft rows allowed but none expected; endpoint verified up).
- Diff scope: exactly `scripts/judge_openjev.py` (modified) + `scripts/test_judge_openjev.py` (new). No TSVs committed (gitignored).

## Assumptions (approval gate reviews these)

1. **TSV schema unchanged.** "Keep those fields as evaluation targets in the report output" is satisfied by the existing `state` column (final_state) plus the labels remaining in the export dataset, which is where evaluation-target consumption happens (this PR's comparison, future G2 human-alignment). No new `outcome_regressions` column is added — the task verb is "keep", nothing parses the TSV, and column work is G6's scope. If the gate prefers the label visible in the TSV, it is a one-line `TSV_COLUMNS` + row addition.
2. **No replacement guidance** in the `regression_risk` instructions (minimal instrument change; RUBRIC_INSTRUCTIONS already supplies evidence grounding).
3. **`quality` question wording stays** despite `final_state` leaving the digest (out of G1 scope; flagged as a known consequence).
4. **Baseline run precedes the edit** in the same worktree (simplest paired comparison; `git show`-style reconstruction was rejected because the script writes reports relative to its own path).
5. **API key**: `OPENJEV_API_KEY` sourced from `/work/.env` `FACTORY_LLM_API_KEY` (verified working today); host fact, never committed.
6. **No CI/Makefile wiring** for the new test file (protected paths, not requested; runs via plain `python3` like the repo's other Python test).
7. `research/` gap report is a dated snapshot — not edited by this PR (the fix lands in code + docstring; the PR body records the closure).

## Context applied from memory/notes

- `research/ai-evals-course-gap-report-2026-12-14.md` G1 row + M5 §1–2 (label leakage, alignment debt) — the requirement source.
- Trilium `notes/handoffs/m5-next-2026-12-03.md` + `docs` mirror (`m5-review-round1/2`): the envelope-unwrap fix in `event_payload` (round-1 finding 1) is what keeps drift/escalation counts honest once labels are gone; the tracked-`.pyc` D2 trap (round-2 R2-1) cannot recur — `__pycache__/` is gitignored and no `.pyc` is tracked.
- `AGENTS.md`: tests-are-the-contract discipline (red-green), docs-with-change rule (judge docstring updated in the same change; no mirrored repo doc describes the digest fields, so no `docs/` edit and no `make sync-trilium` need).
- `config/repos.toml` factory entry: `scripts/**` protected → tier3 + `Protected paths:` declaration in the PR body.

## Scope

- `scripts/judge_openjev.py`
- `scripts/test_judge_openjev.py`

## Protected paths declared

- `scripts/**`

## Acceptance criteria

- scripts/test_judge_openjev.py passes under plain `python3` (stdlib unittest, exit 0), and its label-leakage tests demonstrably fail against the pre-fix judge (red recorded, then green after fix)
- build_digest output for any export record contains neither `outcome_regressions` nor `final_state` keys, and still carries the evidence fields (task_id, repo, prompt, tier, drift/escalation counts, escalation_count, findings_by_severity, verdicts_summary, plan_version_count, run_count)
- The serialized systemone payload (digest + server_instructions + questions) contains no label field name, no state value from the record, no `ground-truth`/`ground truth` wording, and no weights/rank_score tokens
- QUESTIONS["regression_risk"].instructions names no record field and no ground-truth wording; all four questions keep types score/score/score/choice with 5/5/5/3 criteria lengths
- TSV report columns still include `state`; TSV schema otherwise unchanged
- scripts/test_check_pr_policy.py still exits 0; `python3 -m py_compile` clean on judge_openjev.py and run_eval.py; run_eval.py's `resolve_api_key` import unaffected
- PR body documents the with-label vs without-label comparison on eval/laya-x.jsonl (10 tasks): per-task quality/plan_accuracy/regression_risk deltas, verdict flips, mean deltas, endpoint/model/date, and the n=10 single-run caveat
- Diff touches exactly scripts/judge_openjev.py (modified) and scripts/test_judge_openjev.py (new); no generated judge-report TSVs committed; PR body declares Protected paths: scripts/**

## Scope extension (approved drift)

- `pr-assets/g1-judge-label-leak/g1-judge-label-leak.svg`

