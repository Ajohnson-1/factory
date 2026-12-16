<!-- factory task 62 · plan-hash f1e0a23b23e13d5aa1ce2e152bddee89b6bc8a08d1462e0fb0d0bd7da18b9bcc · tier Tier3 -->

# Add confidence-threshold spot-check routing to the OpenJev judge

## Plan

# G10 — judge confidence for routing (report-only)

## Context

`scripts/judge_openjev.py` parses per-answer confidence (`answer_confidence`, L288–297) and prints it into the rationale (`parse_answers`, L330–342), then discards it. Gap report `research/ai-evals-course-gap-report-2026-12-14.md` L261 (G10) asks for: a configurable confidence threshold that flags low-confidence records into a spot-check report section, plus flag-precision tracking where labels exist. Hard constraint from the task: **report routing for human review only — never auto-escalate, never gate** (the script's existing "informational, never gating" stance, module docstring L33–37, is extended, not changed).

Facts driving the design:

- Sample report `eval/judge-report-20261208T174016Z.tsv`: per-field confidences cluster 0.00–0.50 and 0.94–0.99; all 10 records have min-field confidence ≤ 0.32. Any sane τ flags a large share of this dataset — the section must report raw counts so the flag rate is visible, not hidden.
- The laya export (what the judge reads) carries **no human-verdict field**. The only label-like data is `outcome_regressions` (`OutcomeRegression` events from the post-merge 7-day watch, `crates/factory-cli/src/main.rs:1203`) plus `state` (`Merged` is terminal, `factory-core/src/state.rs:24`). The regression_risk question already calls this field the ground-truth label.
- `scripts/run_eval.py:64` imports `resolve_api_key` from this module — the public surface must stay import-stable.
- Reports are gitignored runtime artifacts (`eval/judge-report-*.tsv`); no in-repo consumer parses the TSV positionally.

## Design

### 1. Threshold knob

- `--confidence-threshold FLOAT`, validated 0.0–1.0 via `argparse.ArgumentTypeError` (same pattern as `parse_weights`, L370–380), default `DEFAULT_CONF_THRESHOLD = 0.5` module constant.
- Default rationale: the gap report frames the low-confidence band as 0.0–0.5 (L153, L261); 0.5 is the natural midpoint. Documented honestly in the docstring: on the 2026-12-08 sample it flags 10/10 records — that is the judge's real confidence profile, and τ is the tuning knob the operator turns after seeing flag rates.

### 2. Confidence plumbing (keep, don't re-parse)

- `parse_answers()` additionally returns `confidences` = `{quality, plan_accuracy, regression_risk, verdict: float|None}` (each via the existing `answer_confidence`, which already clamps and rejects NaN/non-numeric) and `min_conf` = minimum of the non-None values, else `None`. Verdict confidence is newly extracted (the systemone contract returns confidence on every answer; today only score-field confidences are read).
- Rationale string format is **unchanged** (existing `(conf 0.22)` rendering stays).
- The fail-soft blank score dict built in `main()` (L464–465, judge call failed) gains the same keys: `confidences={}`, `min_conf=None`.
- Aggregate = min over the four answers: the judge is routed on its least confident answer. Single-field uncertainty is exactly what a spot-check queue exists to catch; a mean would hide it.

### 3. Per-record flag + TSV columns

- `flag_state(min_conf, tau)` → `"yes"` (min < τ), `"no"` (min ≥ τ), `"?"` (no confidence available: failed judge call or all-malformed confidences). Missing confidence never silently reads as confident; `?` is the fail-soft convention already used for blank scores (`?` in rationale).
- `TSV_COLUMNS` gains `min_conf` and `flagged` after `verdict`, before `rationale` (machine columns grouped; `rank_score` still appended last under `--post-hoc`). `min_conf` renders `%g` or empty.

### 4. Spot-check section (the deliverable)

Appended to the **same** report file after the TSV body, separated by a blank line, every line `# `-prefixed so `grep -v '^#'` recovers strict TSV (documented in the docstring):

```
# --- spot-check: low-confidence records for human review (min_conf < 0.5) ---
# routing for human review only — informational; never gates a factory run, never escalates a task.
# task_id	repo	state	verdict	min_conf	quality	plan_accuracy	regression_risk	outcome_label
2	discordmod	Received	good	0.09	2.7375	6.31475	0.169	unlabeled
...
# flag summary: 10/10 records flagged (tau=0.5); flagged outcome labels: 2 regressed, 1 clean, 7 unlabeled
# flag precision (regressed / (regressed + clean) among flagged): 0.667
```

- Precision denominator 0 → `# flag precision: not measurable (0 flagged records carry an outcome label)` — the "where labels exist" conditional made literal.
- stdout stays pure TSV (header + rows) so pipes keep working; the stderr summary line gains the flag count (`judge: 10 task(s) -> <path> (10 flagged low-conf, tau=0.5)`).

### 5. Flag-precision label semantics

New helper `record_outcome_label(record)`:

- `"regressed"` — `outcome_regressions` non-empty (the OutcomeRegression event *is* the label, any state).
- `"clean"` — empty and `state == "Merged"` (terminal; the post-merge watch ran).
- `"unlabeled"` — everything else (never merged / watch not applicable).

Documented caveats (docstring + section comment): (a) these are **outcome labels from post-merge sensing, not human verdicts** — the export format has no human-label field today; when one is added, the section reads it from the same record dict. (b) A record merged inside the 7-day watch window counts as clean prematurely; the raw counts (regressed/clean/unlabeled) are exposed so any reader can audit the denominator.

### 6. Never-gate invariant

Exit codes unchanged (0; 2 = reachability gate). No factory CLI/store/daemon calls — flags are report text. The docstring states it explicitly, mirroring the M3 post-hoc policy paragraph.

```mermaid
flowchart LR
  A[answers + confidence] --> B[parse_answers: confidences, min_conf]
  B --> C{min_conf < tau?}
  C -- yes --> D[flagged=yes row]
  C -- no --> E[flagged=no row]
  C -- none --> F[flagged=? row]
  D --> G[report .tsv body]
  E --> G
  F --> G
  G --> H["# spot-check section: flagged rows + outcome labels + precision line"]
```

## Files to touch

| File | Change |
|---|---|
| `scripts/judge_openjev.py` (protected) | All logic: docstring paragraph on confidence routing; `DEFAULT_CONF_THRESHOLD`; `--confidence-threshold` arg + validator; `parse_answers` returns `confidences`/`min_conf`; `flag_state`, `record_outcome_label`, spot-check section builder; `TSV_COLUMNS` += `min_conf`,`flagged`; report writer appends section; stderr summary; `main(argv=None, report_dir=None)` — `report_dir` is a test seam (default None → today's `repo_root/eval` behavior), CLI unchanged. |
| `scripts/test_judge_openjev.py` (new, protected) | stdlib unittest, offline, following `test_check_pr_policy.py` conventions (importlib module load, no pytest). |
| `Makefile` (protected) | One comment line: `judge` target ARGS doc mentions `--confidence-threshold`. |
| `docs/usage-examples.md` | §9: one sentence — judge flags min-confidence < τ records into a `#`-comment spot-check section of the report; informational, never gating. |

Not touched: `scripts/run_eval.py` (imports `resolve_api_key` only — unaffected), `config/repos.toml`, `docs/onboarding/discordmod.md` (its "scores it writes are informational" statement stays true), `.github/workflows/*` (no CI hook added — see Assumptions).

## Test strategy (`scripts/test_judge_openjev.py`)

Offline only — no network, no live endpoint. Stub `judge.http_get_json` (returns `{"data":[{"id": model}]}`), `judge.http_post_json` (canned systemone answers), `judge.resolve_api_key` (→ None); drive `main([dataset, "--confidence-threshold", "0.5"], report_dir=tmpdir)`; capture stdout via `contextlib.redirect_stdout`; dataset = 3-record JSONL fixture in the temp dir (one low-conf record with `outcome_regressions` populated, one high-conf `Merged` record with empty regressions, one record whose answers lack confidence).

Cases:
1. `parse_answers`: per-field confidences incl. verdict extracted; `min_conf` = min of present values; missing/NaN/non-numeric confidence → None; out-of-range clamped by `answer_confidence`; rationale format unchanged; fail-soft note path unchanged.
2. `flag_state`: below τ → yes; equal τ → no (strict <); above → no; None → `?`.
3. `record_outcome_label`: non-empty → regressed; empty+Merged → clean; empty+other state → unlabeled.
4. End-to-end: TSV has `min_conf`/`flagged` columns with expected values; report file contains the `#` spot-check section with the flagged task id and the precision line computed from the fixture (denominator 1 here); stdout remains pure TSV; exit 0.
5. No-label dataset: precision line reads "not measurable".
6. `--confidence-threshold 1.5` and `-0.1` → argparse error (SystemExit 2).

Run: `python3 scripts/test_judge_openjev.py` (plain python3, matching repo convention; also runnable in the runner container).

## Verification evidence plan

1. `python3 scripts/test_judge_openjev.py` — all cases green, offline.
2. `python3 scripts/judge_openjev.py --help` — flag documented with default 0.5.
3. The stubbed end-to-end test output *is* the report-shape proof (a `.tsv` with columns + section written to a temp dir); a throwaway fixture run during implementation shows the rendered section.
4. `python3 -c "import scripts/run_eval.py"`-style import check: `run_eval.py` still imports (it only needs `resolve_api_key`).
5. Live `make judge` against 192.168.0.126:8088 is **operator-side and not required** — the task container's egress allowlist (crates.io + Trilium) cannot reach the LAN model server; the reachability gate behavior is unchanged and out of scope to re-prove.

## Assumptions (for the approval gate)

1. **Label source**: laya exports carry no human-verdict field; flag precision is computed against `outcome_regressions` + terminal `Merged` state (post-merge outcome labels), clearly labeled as such in the report and docstring. "Where human labels exist" is honored literally: the precision line degrades to "not measurable" when no flagged record carries a label. Building a human-labeling loop is out of scope (and the task forbids acting on judge output beyond reporting).
2. **Default τ = 0.5**, min-over-four-answers aggregate, strict `<` comparison.
3. **Spot-check lives as a `#`-comment section in the same `judge-report-<stamp>.tsv`** (the task says "section"; one artifact, one timestamp; `grep -v '^#'` recovers strict TSV). No second file.
4. **New columns inserted before `rationale`** — no in-repo consumer parses the TSV positionally; external operators re-derive columns by header.
5. **No CI hook for the new test**: `recheck.yml` is specific to `check_pr_policy.py` (the PR-policy judge); the eval-judge test follows the repo's plain-`python3` convention and is run by the implementer/reviewer, not wired into workflows.
6. `report_dir` keyword on `main()` is a test seam only, not a CLI knob.

## Acceptance criteria

1. `python3 scripts/judge_openjev.py --help` shows `--confidence-threshold` with documented default 0.5; values outside [0,1] fail with an argparse error (exit 2).
2. Report TSV carries `min_conf` and `flagged` columns; a record is `flagged=yes` iff its min answer confidence < τ, `no` when ≥ τ, `?` when no confidence is available; rationale format unchanged.
3. The report file ends with a `#`-prefixed spot-check section listing every flagged record (task_id, repo, state, verdict, min_conf, scores, outcome label) plus a summary line with flag count, outcome-label breakdown, and flag precision — or "not measurable" when no flagged record carries an outcome label.
4. `python3 scripts/test_judge_openjev.py` passes offline (no network access) covering confidence parsing, flagging, label semantics, precision math, and a stubbed end-to-end `main()` run.
5. Exit codes, the reachability gate (exit 2), and fail-soft per-record behavior are unchanged; `make judge` invocation shape unchanged (new flag rides `ARGS`); no code path in the script invokes factory CLI, store, or daemon APIs.
6. Docs updated in the same change: module docstring (threshold, section format, precision semantics + caveats, never-gate statement), Makefile `judge` ARGS comment, `docs/usage-examples.md` §9.

## Scope

- `scripts/judge_openjev.py`
- `scripts/test_judge_openjev.py`
- `Makefile`
- `docs/usage-examples.md`

## Protected paths declared

- `scripts/**`
- `Makefile`

## Acceptance criteria

- python3 scripts/judge_openjev.py --help shows --confidence-threshold with documented default 0.5; values outside [0,1] exit 2 with an argparse error
- Report TSV carries min_conf and flagged columns; flagged=yes iff min answer confidence < tau, no when >= tau, ? when no confidence is available; rationale string format unchanged
- Report file ends with a #-prefixed spot-check section listing every flagged record (task_id, repo, state, verdict, min_conf, scores, outcome label) plus a summary with flag count, outcome-label breakdown, and flag precision, or 'not measurable' when no flagged record carries an outcome label
- python3 scripts/test_judge_openjev.py passes offline with no network access, covering confidence parsing, flagging, outcome-label semantics, precision math, and a stubbed end-to-end main() run
- Exit codes, the reachability gate (exit 2), and fail-soft per-record behavior are unchanged; make judge invocation shape unchanged; no code path invokes factory CLI, store, or daemon APIs
- Module docstring, Makefile judge ARGS comment, and docs/usage-examples.md section 9 document the threshold, section format, precision semantics and caveats, and the never-gate statement

## Scope extension (approved drift)

- `pr-assets/judge-confidence-routing/spot-check-routing.svg`

