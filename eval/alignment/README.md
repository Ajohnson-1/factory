# eval/alignment — human alignment set for the OpenJev judge

Gap G2 (`research/ai-evals-course-gap-report-2026-12-14.md`): the judge had
no alignment measurement against humans — no binary PASS/FAIL labels, no
held-out split, no TPR/TNR, no Cohen's κ. This directory is the alignment
leg; the machinery is `scripts/judge_alignment.py` (run it via
`make alignment ARGS='…'`, or `python3 scripts/judge_alignment.py` in the
runner image / any python ≥ 3.11).

Course anchors honored here: binary PASS/FAIL per failure mode, ~100-label
corpus target, double-label ~20 for κ (>0.6 acceptable, >0.8 strong), a
held-out test split, and BOTH error rates reported (TPR and TNR — accuracy
alone hides a judge that just says PASS all day).

## Files

| File | Standing | What |
| --- | --- | --- |
| `labels.jsonl` | TRACKED (input) | one row per `(task_id, question, labeler)`; `question ∈ {quality, plan_accuracy, regression_risk}`, `label ∈ {PASS, FAIL}`, `label_kind ∈ {human, machine}` |
| `RUBRIC.md` | TRACKED (input) | v1 rubric: observable PASS/FAIL per failure mode, edge rules, worked examples, ignore-list, changelog |
| `finding-labels.jsonl` | TRACKED on first use | reviewer-FP labels from `reclassified_by` stamps; absent while the export carries zero reclassified findings |
| `packets/` | gitignored (artifact) | `pack-<exportsha12>.md` worksheet + `inbox-<exportsha12>.tsv` (the human's labeling surface) |
| `alignment-report-*.tsv`, `alignment-summary-*.tsv` | gitignored (artifact) | per-task and per-question `report` output |

The tracked/gitignore split mirrors the repo convention: eval INPUTS are
tracked (`eval/cases.jsonl`), regenerated ARTIFACTS are ignored
(`eval/judge-report-*.tsv`) — the self-driver dirty-check counts untracked
files.

## Label row schema

```json
{"task_id":7,"question":"regression_risk","label":"FAIL",
 "labeler":"machine:outcome_regressions","label_kind":"machine",
 "provenance":{"merged_at":"2026-12-01T20:12:52.710375605Z","watch_days":7,
               "window_elapsed":true,
               "observed_sha":"443a2b737d0c7a9dc87b4e215d8b9b859ee7e7db"},
 "split":"dev","labeled_at":"2026-12-15T22:24:30Z","rubric":"v1"}
```

- **Effective label** per `(task, question)` = latest **human** row, else the
  machine row. Machine seeds are provisional ground truth a human can
  override — write a human row and it wins, in any file order.
- **Machine rows are derived data**: `seed` regenerates them wholesale from
  the given export. Re-running seed on an unchanged export is byte-stable —
  a machine row whose content did not change keeps its original
  `labeled_at`; a row whose content changed (export refresh) gets a fresh
  one. **Human rows are append-only and never machine-touched.**
- `provenance` on machine rows carries the outcome-sensor evidence
  (`observed_sha` for FAIL; `merged_at`/`watch_days`/`window_elapsed` for
  PASS; `provisional: true` while the 7-day watch window is open).

## The loop

```bash
# 0. refresh the corpus from the live store (operator step; grows past the
#    committed 10 as the daemon produces tasks)
make cli ARGS='export laya --out eval/laya-refresh.jsonl'

# 1. machine ground truth first (idempotent; re-run after every refresh)
make alignment ARGS='eval/laya-refresh.jsonl seed'

# 2. the human labeling surface
make alignment ARGS='eval/laya-refresh.jsonl pack'
#    -> eval/alignment/packets/pack-<sha>.md  (worksheet per task)
#    -> eval/alignment/packets/inbox-<sha>.tsv (task x question, label blank)
#    a human fills PASS/FAIL in the inbox (blank = skip, never a guess)

# 3. labels in (explicit labeler — no silent identity)
make alignment ARGS='ingest eval/alignment/packets/inbox-<sha>.tsv --labeler jane'

# 4. agreement on the double-labeled subset
make alignment ARGS='kappa'

# 5. the deliverable metric: judge TPR/TNR/precision/recall per question
make alignment ARGS='eval/laya-refresh.jsonl report'            # test split
make alignment ARGS='eval/laya-refresh.jsonl report --split all' # + per-split
make alignment ARGS='eval/laya-refresh.jsonl report --human-only'

# reviewer-role tranche (precision side)
make alignment ARGS='eval/laya-refresh.jsonl findings'
```

`report` runs the LIVE judge (same transport + fail-soft ladder as
`judge_openjev.py`: exit 2 pre-flight when `/models` is unreachable or the
model is not served; a single failed call is blanked, excluded, warned).
Its header pins model id, sha256 of the questions block + server
instructions, sha256 of `labels.jsonl`, and the rubric version (G6-style
pinning) — scores from different pins are never compared.

## The no-self-labeling rule

Judge output is never a label source, anywhere. Human rows enter
`labels.jsonl` only via:

1. `ingest` — an explicit human filled the inbox and named themselves
   (`--labeler` is required);
2. `seed`'s reclassification extraction — a human reclassified a finding in
   the store (`reclassified_by` stamped; 8A §2), which the seed only
   surfaces.

Machine rows come from the outcome sensor only (12A §2: `OutcomeRegression`
is the only legal event from a terminal state) — never from the judge's
verdicts, never from merge state. Reviewer-self-filed false positives
(`class=false_positive`, `reclassified_by=null`) are EXCLUDED from labels
and counted by `seed`: counting them would be silent self-labeling.
`report` and `kappa` only READ `labels.jsonl`; `report`'s judge output rides
the metrics TSVs and never the label file.

## Split

Deterministic and versioned: `dev` iff `int(md5("alignment-v1:<task_id>"),
16) % 10 < 7` (70/30). One function (`split_for`) shared by every
subcommand, so a task lands in the same split everywhere; unit-tested for
stability. Re-splitting means bumping the salt — a deliberate, versioned
act, never silent. `report` defaults to `--split test` (the held-out set);
`--split all` prints the per-split breakdown.

## Cohen's κ

`kappa` computes per-question Cohen's κ + raw agreement over the
double-labeled subset (≥2 distinct HUMAN labelers; machine rows never enter
agreement math), pairwise over labeler pairs. Course thresholds: κ > 0.8
strong, > 0.6 acceptable, below that insufficient. With no double labels it
prints the second-labeler backlog instead of failing. Degenerate marginals
(both labelers constant on one category) read n/a, flagged in code.

## regression_risk circularity caveat

`build_digest` still ships `outcome_regressions` + `final_state` to the
judge (G1's fix is a separate task), so `regression_risk` metrics until G1
lands measure that leak, not judgment. Every `report` prints the caveat.
The label file is the stable half that survives G1: the same labels score
the fixed instrument without re-labeling.

## Gating rule

Questions/rubric changes bump the rubric version (RUBRIC.md changelog +
`RUBRIC_VERSION`) and must be re-scored against the SAME label set before
merge. The report header pins make cross-version comparison mechanically
visible rather than silently wrong.

## The human backlog (stated precisely)

What ships now, seeded from the committed `eval/laya-x.jsonl`: **4 machine
`regression_risk` labels** — task 7 FAIL (outcome_regression observed
2026-12-03, in-window, `observed_sha` recorded), tasks 1/3/9 PASS (merged
2026-12-01, windows elapsed, clean). **Zero finding-label rows** (zero
reclassified/false-positive findings in the committed export — the
mechanism is ready; rows materialize when the operator exports a store
carrying reclassifications, or produces some via the `factory finding`
override).

What still needs a human:

1. **quality**: 100% human — zero derivable from records (merge/state is not
   a quality label, 8A §2). Label the worksheet.
2. **plan_accuracy**: 100% human — needs a human reading plan bodies vs
   actual work on the worksheet.
3. **regression_risk**: the 4 seeded rows are machine ground truth
   (12A outcome sensing), human-confirmable/overridable; the 6 non-Merged
   committed tasks (and the equivalent share of a 100-task corpus) need
   human judgment or stay null.
4. **κ double-label**: ~20 tasks × 3 questions need a second human labeler
   (the course's minimal κ set; >0.6 acceptable, >0.8 strong).
5. **Reviewer findings**: FP labels exist only where reclassifications
   exist (zero committed). The recall side — defects reviewers missed — is
   deferred to N-1 replay (G3/G11); `findings` states this and never fakes
   it.
6. **100-task target**: operator-driven — `make cli ARGS='export laya
   --out eval/laya-refresh.jsonl'` against the live store as it grows, then
   re-run `seed` + `pack`. The pack prints progress against the target and
   never fabricates rows.

## Tests

`python3 scripts/test_judge_alignment.py` — stdlib unittest, fully offline:
split determinism, the seed matrix on synthetic exports, κ known-value
closed forms, metric math incl. zero-denominator `n/a` and Wilson bounds,
ingest validation, pack evidence fields, argv normalization, and the
report pre-flight exit-2 path. What it does NOT cover: a live `/systemone`
round trip (the endpoint's answer shape is probed by the first operator
run; the noul ≥ 0.5 fallback is documented in the script).