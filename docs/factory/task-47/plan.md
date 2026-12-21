<!-- factory task 47 · plan-hash d3ea70c23697551533928142877dbee7f0785f1b6b2ff3038b1be51430bb91b9 · tier Tier3 -->

# Add human-alignment labeling pack and judge TPR/TNR report

## Plan

# G2 — Human alignment set for the OpenJev judge and reviewer roles

## Context

Gap report G2 (`research/ai-evals-course-gap-report-2026-12-14.md:253`): no human-labeled alignment set, no dev/test split, no TPR/TNR/precision/recall, no Cohen's κ; the only scored sample is the 10-record `eval/laya-x.jsonl`, and the latest judge TSV shows contradictory verdicts (3 `Merged` tasks scored quality ≈7.7–8.3 yet `bad`; a `Received` task with quality 2.7 scored `good`). Course anchors: binary PASS/FAIL per failure mode, ~100 labels, double-label ~20 for κ (>0.6 acceptable, >0.8 strong), held-out test split, both error rates reported.

Memory check (Trilium `omp-memory` summary + `notes/factory` tree): no prior alignment work recorded — greenfield. `eval/cases.jsonl` (10 legacy cards) and `run_eval.py cases` are a judge-*drift* canary, not alignment; this task builds the missing alignment leg.

Repo facts that shape the design:
- `eval/laya-x.jsonl`: 10 tasks; 4 `Merged` (tasks 1, 3, 7, 9 — merged 2026-12-01, 7-day outcome windows elapsed as of 2026-12-15); task 7 carries the only `outcome_regression` (observed 2026-12-03, in-window). 7 findings, classes `human_question`/`non_blocking_suggestion` only — **zero** `false_positive` rows and no `reclassified_by` anywhere in the committed export.
- **Export hole**: `findings_all` (crates/factory-store/src/sqlite.rs:1046) returns `(id, head_sha, Finding)`; `Finding` has no `reclassified_by`, and reclassification overwrites `class` in place. So an export cannot distinguish a human FP reclassification from a reviewer-self-filed `false_positive` — seeding reviewer labels from reclassifications would be silent self-labeling, which this task forbids. An additive export fix is a prerequisite, not scope creep (8A §2 defines the reviewer-accuracy dataset as computed from exactly these rows).
- `config/repos.toml` factory entry protects `scripts/**`, `Makefile`, `crates/factory-store/**` → this PR's body must declare those after a `Protected paths:` marker (check_pr_policy.py contract); tier3.
- `.gitignore` convention: eval *inputs* tracked (`cases.jsonl`), regenerated *artifacts* ignored (`judge-report-*.tsv`, `laya-m5-*.jsonl`) — the self-driver dirty-check counts untracked files. Alignment artifacts follow the same split.
- Python 3.11 stdlib only (verified: `fromisoformat` parses the export's nanosecond `Z` timestamps; `tomllib` available, same as `run_eval.py`).

## Design

```mermaid
flowchart LR
  E["factory export laya<br/>(operator refresh)"] --> P["judge_alignment.py pack<br/>worksheet + inbox TSV"]
  P --> H["human labels<br/>PASS/FAIL per mode"]
  H --> I["ingest<br/>→ labels.jsonl (human rows)"]
  E --> S["seed<br/>→ machine rows + FP rows<br/>(outcome_regressions, reclassified_by)"]
  I --> K["kappa<br/>Cohen's κ on double-labeled subset"]
  S --> K
  I --> R["report (live judge,<br/>binary PASS/FAIL questions,<br/>test split)"]
  S --> R
  R --> G["gate evidence:<br/>TPR/TNR/precision/recall per question"]
```

### 1. Label file format — `eval/alignment/labels.jsonl` (tracked)

One JSONL row per `(task_id, question, labeler)`; `question ∈ {quality, plan_accuracy, regression_risk}`; `label ∈ {PASS, FAIL}`; `label_kind ∈ {human, machine}`.

```json
{"task_id":7,"question":"regression_risk","label":"FAIL","labeler":"machine:outcome_regressions","label_kind":"machine","provenance":{"observed_sha":"443a2b7…","merged_at":"2026-12-01T20:12:52Z","watch_days":7,"window_elapsed":true},"split":"test","labeled_at":"2026-12-15T…Z","rubric":"v1"}
```

Rules: effective label per `(task, question)` = latest **human** row, else machine row (machine seeds are provisional ground truth a human can override); machine rows are derived data — `seed` regenerates them wholesale from the given export, human rows are append-only and never machine-touched. `kappa` uses **human rows only**. `report` never writes labels; `seed` never writes `label_kind=human` rows except reclassification extractions (whose human actor is stamped in the store). That is the code-level guarantee of "no silent self-labeling by the judge" — judge output is never a label source anywhere.

Reviewer findings get a second file, `eval/alignment/finding-labels.jsonl` (appears on first use; zero rows for the committed export): one row per `(task_id, finding_id)` with `reviewer`, `head_sha`, `label:"false_positive"`, `labeler:"human:<reclassified_by>"`, `label_kind:"human"` (the reclassification IS a human action — the seed only surfaces it). Findings with `class=false_positive` and `reclassified_by=null` are reviewer-self-filed: **excluded** from labels, counted in `seed`'s report.

### 2. Split — deterministic, versioned

`split(task_id) = "dev" if int(md5("alignment-v1:{task_id}"),16) % 10 < 7 else "test"` (70/30). Salt version `alignment-v1` — re-splitting is a deliberate versioned act, never silent. `pack` prints it per task; `report` defaults to `--split test`, `--split all` prints per-split breakdown. Shared by all subcommands (one function, unit-tested for stability).

### 3. `scripts/judge_alignment.py` — one entry, six subcommands (run_eval.py multi-mode precedent)

- **`pack <export.jsonl> [--target 100]`** — writes `eval/alignment/packets/pack-<exportsha12>.md` (per-task worksheet: prompt, plan-version bodies truncated, runs table, findings with rationale excerpts, verdicts, escalation summaries, outcome regressions, trace_path refs + note that trace bodies don't ship in exports) and `packets/inbox-<exportsha12>.tsv` (one row per task×question, `label` column blank for the human — spreadsheet-friendly, the course's baseline-surface). Prints progress: tasks in export vs target, labeled/missing item counts. Target 100 is corpus-driven: the live store grows beyond the committed 10; the pack works on ANY export and reports the gap honestly. Generated files are gitignored (artifact standing).
- **`ingest <inbox.tsv> --labeler <name>`** — validates (label ∈ PASS/FAIL, blank = skip; unknown question/task → error; duplicate `(task,question,labeler)` refused unless `--force`), appends human rows to `labels.jsonl` with explicit labeler (no silent identity — flag required).
- **`seed <export.jsonl>`** — regenerates machine rows: `state==Merged` + `outcome_regressions` non-empty → `regression_risk: FAIL` (provenance: observed_sha); `Merged` + empty + watch window elapsed (`merged` event timestamp + `outcome_watch_days` from `config/repos.toml` via tomllib, default 7) → `PASS`; window not elapsed → `PASS` with `provisional:true`. Non-Merged tasks get **no** regression seed (the outcome sensor only covers merged tasks — 12A: OutcomeRegression is the only legal event from a terminal state). Findings with `reclassified_by != null` → finding-label rows; reviewer-self-filed FPs excluded + counted. Idempotent (re-run after export refresh; human rows persist).
- **`kappa`** — Cohen's κ per question over the double-labeled subset (≥2 distinct human labelers, pairwise over labeler pairs), raw agreement, n, course-threshold interpretation (0.6/0.8); machine rows excluded; with no double labels prints the backlog list instead of failing.
- **`findings`** — per-reviewer FP rate from the export + finding-labels (reviewer-role alignment tranche report; the recall side — defects reviewers missed — is not labelable from records and needs N-1 replay, G3/G11; stated, not faked).
- **`report <export.jsonl> [--split test] [--human-only]`** — the deliverable metric script. Runs the **live** judge (same transport/imports as `judge_openjev.py`: `resolve_api_key`, `http_post_json`, `build_digest`, fail-soft ladder — exit 2 pre-flight when `/models` is unreachable or the model isn't served; per-record failures blanked, excluded, warned). Per labeled test-split task: ONE `/systemone` call with three **binary** questions — `type:choice`, criteria `PASS`/`FAIL`, instructions mirroring the judge's own criterion ladders — under the unchanged `RUBRIC_INSTRUCTIONS` framing (imported, not modified; the instrument under test keeps its framing, only the readout becomes binary). Per question: 2×2 counts, TPR, TNR, precision, recall, F1, Wilson 95% CI (stdlib), n, provenance mix (human vs machine), undefined rates printed `n/a` (never 0/0), small-n WARNING below 10 labeled test items. Report header pins: model id, sha256 of the questions block + server instructions, sha256 of `labels.jsonl`, rubric version (G6-style pinning for this report). **Circularity caveat printed**: `build_digest` still includes `outcome_regressions` + `final_state` (G1's fix, a separate task), so `regression_risk` metrics until then measure the leak, not judgment — the label file is the stable half that survives G1. Writes `eval/alignment/alignment-report-<stamp>.tsv` (per-task) + `alignment-summary-<stamp>.tsv` (per-question metrics); gitignored.

### 4. `eval/alignment/RUBRIC.md` (tracked, v1)

Course-style six-part entries: observable PASS/FAIL definition per failure mode, edge rules, ≥2 worked examples per label taken from real tasks in the export, ignore-list, version + changelog. The binary cuts (assumptions, versioned and changeable only deliberately): **quality** FAIL = judge-ladder levels 0–1 ("fails to fulfill" / "partially fulfills with major gaps"), PASS = levels 2–4; **plan_accuracy** FAIL = levels 0–1 ("diverge entirely" / "track little"), PASS = "roughly track" and above; **regression_risk** FAIL = any observed regression (matches the binary OutcomeRegression event semantics), PASS = none observed. Edge rule: non-Merged tasks → `regression_risk` left null (excluded from metrics) unless a human elects PASS "nothing shipped"; provisionally-windowed seeds flagged. Reviewer finding-validity definition + the self-filed-FP exclusion rule.

### 5. Export enabling fix (Rust, minimal, additive)

- `crates/factory-store/src/sqlite.rs`: new method `findings_all_with_reclass(task_id) -> Result<Vec<(i64, String, Finding, Option<String>)>>` — same query as `findings_all` plus the `reclassified_by` column. New method (not a signature change) so `factory-tui` (protected) is untouched. Test: insert two findings, reclassify one, assert `Some(actor)` / `None` round-trip.
- `crates/factory-cli/src/main.rs` `laya_line`: use the new method; each finding row gains `"reclassified_by": <actor|null>`. Extend `cmd_export_writes_one_parseable_line_per_task` to insert + reclassify a finding and assert the key ships.
- `make test` green; TUI/CLI behavior otherwise unchanged.

### 6. Operator surface

- `Makefile`: `alignment` target mirroring `judge` (docker one-shot, `--network=host`, `/opt/discordmod/.env` read-only mount when present, `OPENJEV_BASE_URL`/`OPENJEV_API_KEY` passthrough): `make alignment ARGS='<export.jsonl> report'`. Protected path — declared in the PR body.
- `docs/usage-examples.md` §9: the alignment loop commands (refresh export → pack → label → ingest → seed → kappa → report).
- `eval/alignment/README.md` (tracked): formats, the loop, the no-self-labeling rule, κ thresholds, split-salt versioning, the regression_risk circularity caveat, and the gating rule: questions/rubric changes bump the version and must be re-scored against the same label set before merge.
- `.gitignore`: add `eval/alignment/packets/`, `eval/alignment/alignment-report-*.tsv`, `eval/alignment/alignment-summary-*.tsv` (artifact standing); `labels.jsonl` + `RUBRIC.md` + `README.md` tracked (inputs, `cases.jsonl` standing).

## First tranche — what ships now, and the exact human backlog

Seeded from the committed `eval/laya-x.jsonl` (verified against the export): **4 machine `regression_risk` labels** — task 7 `FAIL` (outcome_regression observed 2026-12-03, in-window, observed_sha recorded); tasks 1, 3, 9 `PASS` (Merged 2026-12-01, windows elapsed, clean). **0 finding-label rows** (zero FP/reclassified findings in the committed export — the mechanism is ready; rows materialize when the operator exports a store carrying reclassifications, or produces some via the `factory finding` override). Committed as `eval/alignment/labels.jsonl` so the tranche is reviewable in the PR.

Still needs a human (stated precisely, per the task):
1. **quality**: 100% human — 0 derivable from records (merge/state is not a quality label; "merge itself is not the label", 8A §2).
2. **plan_accuracy**: 100% human — needs a human reading plan bodies vs actual work on the worksheet.
3. **regression_risk**: the 4 seeded rows are machine ground truth (12A outcome sensing), human-confirmable; the 6 non-Merged committed tasks (and the equivalent share of a 100-task corpus) need human judgment or stay null.
4. **κ double-label**: ~20 tasks × 3 questions need a second human labeler (G2's minimal step; course κ > 0.6 / > 0.8).
5. **Reviewer findings**: FP labels only exist where reclassifications exist (0 committed); the recall side is deferred to N-1 replay (G3/G11) — out of scope, named.
6. **100-task target**: operator-driven — `make cli ARGS='export laya --out eval/laya-refresh.jsonl'` against the live store as it grows, then re-run `seed` + `pack`; the pack prints progress vs target and never fabricates rows.

## Test strategy & verification

- `scripts/test_judge_alignment.py` (stdlib unittest, `python3 scripts/test_judge_alignment.py`, test_check_pr_policy.py convention; fully offline): split determinism/stability; seed matrix on synthetic exports in a tempdir (merged+regression→FAIL; merged clean+elapsed→PASS; merged clean not elapsed→provisional; non-Merged→no label; reclassified FP→human row; self-filed FP→excluded; idempotent re-seed; human-overrides-machine precedence); κ on hand-computed labeler pairs (known-value closed form) + machine-row exclusion + empty-subset path; metric math on hand-built confusion matrices incl. zero-denominator `n/a` and Wilson bounds; ingest validation (bad label/duplicate/blank); pack worksheet carries the required evidence fields.
- `make test` (workspace) for the store/CLI changes; new store round-trip test + extended CLI export test.
- Seed run on the committed export: exactly 4 machine rows (7=FAIL, 1/3/9=PASS) with provenance; re-run adds nothing.
- `kappa`/`pack`/`ingest` smoke offline; `report`'s metric core unit-tested, live call verified only if the endpoint is reachable from the implementer environment (same honesty rule as `run_eval.py cases` — the pre-flight fail-soft exit-2 path IS the offline-verifiable behavior).

## Assumptions (for the approval gate)

1. Binary cuts for quality/plan_accuracy = levels 0–1 of the judge's own 5-level ladders (rubric v1, versioned; the cut is a documented rubric decision, not a hidden threshold).
2. regression_risk FAIL = any observed regression (matches the binary event semantics).
3. Split salt `alignment-v1`, 70/30 dev/test, deterministic by task_id.
4. Binary readout = `choice` questions with PASS/FAIL criteria, three per call, under the existing `RUBRIC_INSTRUCTIONS` (the proven `/systemone` contract from `judge_openjev.py`; fallback to `noul` ≥ 0.5 only if the endpoint rejects 2-criteria choices — noted as the single implementation risk, detectable in the first live run).
5. `report` measures the CURRENT instrument (`build_digest` as-is); regression_risk circularity is flagged in every report until G1 lands — G1/G2 stay separate tasks per the gap report.
6. Machine regression seeds are valid ground truth pending human override; metrics report the provenance mix and offer `--human-only`.
7. The `reclassified_by` export fix is in scope as the prerequisite for sound FP seeding; `findings_all_with_reclass` (additive) avoids touching protected `factory-tui`.
8. The 100-task target is corpus-driven; export refresh is an operator step (host DB/daemon not reachable from the checkout).
9. `make alignment` target ships with the script (protected-path declaration in the PR body: `scripts/**`, `Makefile`, `crates/factory-store/**`).

## Risks

- Live endpoint unreachable in CI → `report` is operator-run like `make judge`/`make eval`; offline tests cover everything but the HTTP call (fail-soft pre-flight is the pinned behavior).
- Small-n statistics for months (4 seeded labels, 10 tasks) → report prints counts, `n/a`, and small-n warnings; Wilson intervals keep the numbers honest; the machinery is what ships now, the numbers stabilize at 100.
- 2-criteria `choice` behavior unprobed on this endpoint → first live run detects it; fallback documented (noul ≥ 0.5) without touching `judge_openjev.py`'s pinned instrument.

## Scope

- `scripts/judge_alignment.py`
- `scripts/test_judge_alignment.py`
- `eval/alignment/**`
- `.gitignore`
- `Makefile`
- `crates/factory-store/src/sqlite.rs`
- `crates/factory-cli/src/main.rs`
- `docs/usage-examples.md`

## Protected paths declared

- `scripts/**`
- `Makefile`
- `crates/factory-store/**`

## Acceptance criteria

- `python3 scripts/judge_alignment.py seed eval/laya-x.jsonl` writes exactly 4 machine regression_risk rows in eval/alignment/labels.jsonl (task 7 FAIL with observed_sha provenance; tasks 1/3/9 PASS with merged_at/watch_days/window_elapsed provenance), zero quality/plan_accuracy rows, zero finding rows; re-running adds nothing (idempotent)
- No code path writes label_kind=human rows except reclassification extraction; report/kappa only read labels.jsonl; judge_openjev.py output is never a label source (README rule + code separation)
- `kappa` computes per-question Cohen's κ + raw agreement on the subset with ≥2 human labelers, excludes machine rows, prints a backlog list (not an error) when the subset is empty; κ math proven by known-value unit tests
- `report` sends binary PASS/FAIL choice questions per failure mode under the imported RUBRIC_INSTRUCTIONS to the live endpoint, and on the test split prints per question: 2×2 counts, TPR, TNR, precision, recall, F1, Wilson 95% CI, n, human/machine provenance mix, `n/a` for undefined rates, small-n warning, and the regression_risk circularity caveat; header pins model id + questions/instructions/label-file sha256 + rubric version; exit 2 pre-flight when the endpoint is unreachable (fail-soft ladder identical to judge_openjev.py)
- Split is deterministic (md5 salt alignment-v1, 70/30) and identical across pack/ingest/seed/kappa/report (unit-tested)
- Export carries reclassified_by: new store test round-trips Some(actor)/None; CLI export test asserts the key ships on a reclassified finding; `make test` green with factory-tui untouched
- RUBRIC.md v1 defines observable PASS/FAIL for quality/plan_accuracy/regression_risk + finding validity, edge rules (non-Merged regression_risk → null; provisional windows), ≥2 worked examples per label from real export tasks, ignore-list, changelog
- eval/alignment/README.md states the exact human backlog: quality + plan_accuracy 100% human; regression_risk non-Merged tasks human-or-null; ~20-task double-label for κ; reviewer FP rows pending store reclassifications; recall side deferred to N-1 replay (G3/G11)
- `make alignment ARGS='eval/laya-x.jsonl report'` runs the report through the runner image (host network + key mount, mirroring `make judge`); Makefile target documented in docs/usage-examples.md §9
- .gitignore ignores eval/alignment/packets/ and alignment report TSVs while labels.jsonl/RUBRIC.md/README.md stay tracked; `pack` writes worksheet + inbox TSV for eval/laya-x.jsonl and prints labeled-vs-target-100 progress
- PR body carries a `Protected paths:` declaration listing scripts/**, Makefile, crates/factory-store/** (check_pr_policy.py marker discipline)

## Scope extension (approved drift)

- `pr-assets/human-alignment/alignment-loop.svg`

## Protected paths touched

- `Makefile`
- `crates/factory-store/src/sqlite.rs`

Protected paths: Makefile, crates/factory-store/**

The implementation touched these registry-protected paths without a declaration in the approved plan version. The approval binding is revoked for the delta (11A §3); this version is forced to Tier3 — protected-path changes are hard to reverse (8A §4) and ride the forced-rollback policy. Approving it approves exactly the files named above.

