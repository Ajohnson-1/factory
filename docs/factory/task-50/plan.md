<!-- factory task 50 · plan-hash 0072f8447a7e86102b40c4b48d8d54e7242ce24909f36135049f2fcd4bcac35e · tier Tier3 -->

# Add standing error-analysis routine and trace-coding tooling

## Plan

# Plan — G4: standing quarterly error-analysis routine

Closes G4 (research/ai-evals-course-gap-report-2026-12-14.md §G4, P1): error analysis is anecdotal — no trace-coding routine, no failure-mode counts, no frequency×harm ranking. Deliverable: documented quarterly procedure + tooling that samples exported tasks, codes them against the existing taxonomies (`EscalationReason`, `FailureKind`, docs/specs/13A §7 failure-mode table), emits a failure-mode frequency-by-harm table, and makes every fixed failure's trace addable to `eval/cases.jsonl`. First coded tranche from the committed `eval/laya-x.jsonl` (10 records — the "laya-x.jsonl-scale" start).

## Context established by investigation

- **Two escalation vocabularies.** The frozen `EscalationReason` enum (`crates/factory-core/src/event.rs:162-177`: LoopCap, BudgetCap, SecurityFinding, ScopeDriftUnresolved, ReviewerDisagreement, InfraFault, PrClosedUnmerged) appears in `escalated` **events**. The `escalations` **table** (what `factory export laya` ships as `escalations[].reason`) carries free-form stable strings written by the orchestrator: `budget_cap` (flow.rs:2219), `security_finding` (review.rs:1754), `factory_merge_guard` (review.rs:596), `pr_closed` (review.rs:729), `infra_fault` (worker.rs:759), `outcome_regression` (worker.rs:2380), `regulator_fault` + `overhead_alert` (worker.rs:985-1050). Four packet reasons have **no enum variant** (factory-core is frozen — worker.rs comments say so explicitly). The tool codes both vocabularies and never force-maps.
- **`FailureKind` is on the wire already**: `agent_run_failed` events carry `kind` verbatim (`event.rs:102-105`). laya-x.jsonl tally: agent×6, ci×4, infrastructure×3. `agent_run_interrupted` is explicitly **not** a failure (12A, `event.rs:89-96`) — interrupted-run streaks are coded as *signals* for open coding, not failures.
- **13A §7 table** (docs/specs/13A-self-modification.md:305-317, 9 rows): rows 1/6/7/8 are mechanically detectable from task exports (`protected_paths_undeclared` event, `infra_fault` packet, `regulator_fault` packet, `factory_merge_guard` packet). Rows 2-5 and 9 need PR-diff inspection or host logs — human-only.
- **`run_eval.py` needs NO change**: `run_cases` honors a per-case `expected_band` (`run_eval.py:190`) — a case carrying its own band is scored without touching `KIND_EXPECT`. Emitted trace cases therefore plug into the weekly drift scan (`make eval` / compose `factory-eval`) as-is.
- **Trace bodies are host-only**: exports ship `runs[].trace_path` references, never bodies (12A §2; gap report M4). Layla-x has 12 non-null trace paths under `/home/factory/factory-traces/`. Trace-body reading is therefore an inherently human, on-host step for flagged records — stated in the doc, not faked by the tool.
- **Case contract** (observed from `eval/cases.jsonl` + `run_eval.py:143-228`): a scored case needs `id`, `title`, `kind`, `verdictText`, and a band from `expected_band` or `KIND_EXPECT`; `source`/`evidence` are inert. Extra provenance fields are harmless.
- **Conventions applied**: stdlib-only python3 scripts with rich module docstrings (`judge_openjev.py`), stdlib-unittest script tests run with plain `python3` (`scripts/test_check_pr_policy.py` precedent), generated report naming `eval/<kind>-report-<utcstamp>.tsv` (judge-report precedent), deliberate dated recalibration notes instead of silent retuning (`run_eval.py:98-103`). Trilium: `notes/factory/handoffs/m5-next-2026-12-03.md` (non-negotiables: docker-only host, tests-as-contract) and `omp-memory` memory summary (repo docs canonical in git; Trilium for session memory).

## Design

```mermaid
flowchart LR
  A["factory export laya"] --> B["sample: seeded deterministic"]
  B --> C["code: machine coding + open signals"]
  C --> D["human open/axial coding in tranche"]
  D --> E["report: frequency x harm table"]
  E --> F["prioritize fixes: top of table"]
  D --> G{"failure confirmed fixed?"}
  G -- yes --> H["add-cases -> eval/cases.jsonl"]
  H --> I["weekly make eval scores new cases"]
```

### 1. New tool: `scripts/error_analysis.py` (stdlib only, argparse subcommands)

Record key is `(export stem, task_id)` — task ids collide across exports.

- **`sample`** — `--files GLOB` (default `eval/laya-*.jsonl`), `--n` (default 100, the course floor; clamped to population), `--seed` (default 0), `--out`. Deterministic `random.Random(seed).sample` over sorted `(export, task_id)` keys; prints/writes one `export_path<TAB>task_id` line per sampled record. Small population (10) = whole population, which is the honest first tranche.
- **`code`** — codes each sampled (or, without `--sample`, all) records into a tranche JSONL (`eval/coding-<quarter>-tranche-NN.jsonl`). Per record, one line:
  ```json
  {"export": "laya-x", "task_id": 7, "repo": "...", "state": "Merged",
   "machine": {"codes": [...], "harm": 3, "evidence": [...]},
   "human": {"codes": [], "harm_override": null, "notes": "", "coder": ""},
   "open_signals": ["..."], "resolution": null}
  ```
  **Machine coding rules** (record-level, deduped set):
  - `event:escalated:<reason>` from `escalated` event payloads (enum names verbatim).
  - `packet:<reason>` from `escalations[]` rows; known packets mapped to enum variants where a variant exists (`budget_cap`→EscalationReason.BudgetCap, `security_finding`→SecurityFinding, `infra_fault`→InfraFault, `pr_closed`→PrClosedUnmerged); unmapped (`factory_merge_guard`, `outcome_regression`, `regulator_fault`, `overhead_alert`) keep packet codes — never force-mapped into the enum.
  - `failure:<FailureKind>` from `agent_run_failed` event `kind`.
  - `13A:<n>` for mechanically detectable §7 rows: 1 (`protected_paths_undeclared`), 6 (`infra_fault` packet or interrupted-run streak), 7 (`regulator_fault` packet), 8 (`factory_merge_guard` packet).
  - `outcome:regression` from `outcome_regressions[]` / `OutcomeRegression` events (the packet row with reason `outcome_regression` is noted, not double-counted).
  - `signal:<name>` for unreconciled failure evidence → also lands in `open_signals` for open coding: interrupted-run streaks without an `infra_fault` packet (Interrupted≠failed, 12A), `ci_completed` with `green:false` (red CI → fix loop, not escalation), `lease_expired` churn, `agent_run_failed` with unknown/missing kind, unknown escalation reason strings, `plan_rejected`/`changes_requested` counts.
  - Taxonomy constants frozen in the script with a comment pointing at `event.rs`; a test parses `event.rs` and asserts the constants match (drift guard — factory-core is frozen, but the guard is cheap and honest).
  **Harm rubric** (machine default per record, human override allowed; documented in the doc): H3 outcome harm (`outcome:regression` or `packet:factory_merge_guard` — merged-then-regressed / boundary breach); H2 escalation harm (any escalation code — task parked for a human); H1 recoverable failure (any `failure:*`, `13A:*`, `signal:*`); H0 no failure signal. Priority H3>H2>H1>H0.
  Re-run behavior: `code` regenerates the `machine` section of an existing tranche and **preserves** `human` sections (merge by record key); it never overwrites human content.
- **`report`** — merges machine+human codes (human codes additive; `harm_override` replaces default), emits the frequency×harm table: per code — `occurrences` (underlying packet rows/events), `records` (distinct tasks), `mean_harm`, `sum_harm`, `rank = occurrences × mean_harm`, plus the record ids. Writes TSV to stdout and `eval/error-analysis-report-<utcstamp>.tsv`; an `open_signals` appendix lists every unresolved signal per task (the human-coder worklist).
- **`add-cases`** — for tranche records with `resolution: "fixed"` (operator knowledge; nothing in the export says "fixed"), emits `eval/cases.jsonl`-format rows: `id` = `trace-<task_id>-<export-stem>`, `source: "trace-coding"`, provenance fields (`task_id`, `export`, `codes`), `kind` = `TRACE:<PRIMARY>` (primary = highest-harm code), `title` = repo + truncated first prompt line, `verdictText` = the record's escalation/outcome-regression summary verbatim (already redacted at export) or a deterministic digest (state, codes, run statuses, CI results, drift paths) when no packet exists, and `expected_band` from a frozen, documented `TRACE_BANDS` map (`outcome:regression`→high, escalations→high, `infra_fault`→mid, red-CI/scope-drift→mid). `--dry-run` prints; `--out FILE` writes; `--append eval/cases.jsonl` appends with **dedup on existing ids**. `run_eval.py` is untouched: the emitted `expected_band` makes the cases scoreable, never SKIP.

### 2. New test: `scripts/test_error_analysis.py` (stdlib unittest, plain `python3`)

1. Taxonomy drift guard: parse `crates/factory-core/src/event.rs`, assert script's `FailureKind`/`EscalationReason` constants match the enum variants.
2. Coding rules on synthetic records: infra failure + `infra_fault` packet → `failure:Infrastructure` + enum-mapped packet + `13A:6`, harm 2; `OutcomeRegression` → harm 3; interrupted-streak without packet → signal + open_signal, **not** a failure code; unknown escalation reason → open signal, no crash.
3. Sampling determinism: same seed+files → identical sample; n>population → all records.
4. Report math on a fixed tranche fixture: counts, mean/sum harm, rank ordering.
5. `code` re-run preserves `human` sections.
6. `add-cases`: only `resolution:"fixed"` records emit; emitted rows carry id/kind/title/verdictText/expected_band ∈ {high,mid,low}; dedup against existing case ids; emitted rows satisfy `run_eval.case_content` inputs.

### 3. New doc: `docs/error-analysis.md` — the standing quarterly procedure

Sections: purpose + course anchor (M2 open→axial coding, ~100 traces, frequency×harm, κ>0.6/>0.8 bar) + G4; when (quarterly, with `docs/ops-quarterly.md`; also after any incident cluster); inputs (`make cli ARGS='export laya --out eval/laya-<date>.jsonl'`; trace bodies host-only); sampling; the three-pass coding procedure (machine pass → human open coding of `open_signals` + trace-body review of flagged records on-host → axial clustering; promotion of a new code to taxonomy = spec change PR, human-only because `docs/specs/**` is protected per 13A §6); taxonomy crosswalk table (enum vs packet reasons vs FailureKind vs 13A rows, with the mechanical/human split per 13A row); harm rubric; report reading + how the ranking drives priorities (intervention order data→prompt→tools→model→settings, M7); the fixed-failure rule (mark `resolution:"fixed"` → `add-cases` → review → append to `eval/cases.jsonl` → weekly scan scores them; first-tranche band verification against the live judge with a dated note, same discipline as the 2026-12-08 `KIND_EXPECT` calibration); artifact naming; **what still needs human coders** (below); first-tranche record.

### 4. Doc wiring

- `docs/ops-quarterly.md`: new `## Error analysis` section before `## Drills` — checklist item (tranche sampled+coded this quarter, frequency×harm report filed, open signals resolved or carried, fixed failures appended to cases.jsonl) linking `docs/error-analysis.md`.
- `docs/usage-examples.md` §9 (~line 181-184, next to `make eval`/`make judge`): one line for the error-analysis commands.
- `research/` gap report: untouched (dated evidence snapshot).

### 5. First coded tranche (deliverable)

Run the tooling on the committed `eval/laya-x.jsonl`: `eval/coding-2026Q4-tranche-01.jsonl` (10 records, machine pass + implementer-as-first-coder human pass resolving open signals) + committed `eval/error-analysis-report-<stamp>.tsv`. Expected machine tallies to reconcile against (computed from the committed export): 42 escalation packet rows (budget_cap×39, security_finding×2, outcome_regression×1); 2 `escalated` events (security_finding×2); 13 `agent_run_failed` (agent×6, ci×4, infrastructure×3); 1 `outcome_regression` event (task 7, Merged); states Merged×4, Escalated×3, Received/AwaitingMerge/Planning×1.

### What still needs human coders (stated per the task)

1. **Scale to the ~100-trace floor**: only 10 records are committed; reaching the course's ~100 needs ~90 more task exports from the live store (`factory export laya`) — quarterly tranches sample the newest exports.
2. **Open-coding pass**: every record with `open_signals` needs a human/LLM coder to assign or map codes; promoting a new code into the taxonomy is a spec change (`docs/specs/**` protected — human-only, 13A §6).
3. **13A rows 2-5, 9**: declared-protected edits, policy-script/workflow rewrites, `protected_paths` relaxation, oscillating gate, daemon crash — need PR-diff inspection or host logs, not task exports.
4. **Trace-body review**: bodies are host-only (12A §2); a human opens `runs[].trace_path` for flagged/ambiguous records (the course's scoped-evidence step).
5. **Harm adjudication** where the machine default misreads context (override + rationale in the tranche).
6. **Band calibration** for `TRACE:*` case kinds: first-tranche verification against the live OpenJev judge, dated note (KIND_EXPECT discipline).
7. **Inter-rater agreement**: one coder → no κ yet; at ≥20 records, double-code ~20% for κ (course bar >0.6/>0.8) — requires a second coder.
8. **Fixed-failure confirmation**: `resolution: "fixed"` is operator knowledge, never in the export.

## Files to touch

| file | change |
|---|---|
| `scripts/error_analysis.py` | new — sample/code/report/add-cases (PROTECTED: `scripts/**`) |
| `scripts/test_error_analysis.py` | new — stdlib unittest suite (PROTECTED: `scripts/**`) |
| `docs/error-analysis.md` | new — the quarterly procedure |
| `docs/ops-quarterly.md` | add Error-analysis section + link |
| `docs/usage-examples.md` | one-line mention |
| `eval/coding-2026Q4-tranche-01.jsonl` | new — first coded tranche artifact |
| `eval/error-analysis-report-<utcstamp>.tsv` | new — generated first report |

Untouched by design: `run_eval.py`, `judge_openjev.py`, `eval/cases.jsonl` (append happens via `add-cases --append` when a failure is confirmed fixed — the tooling makes it addable, which is the deliverable), Makefile, compose.yaml, docs/specs/.

## Verification

1. `python3 scripts/test_error_analysis.py` → exit 0 (plain python3, stdlib only, no docker/network — `test_check_pr_policy.py` local-run precedent).
2. `python3 scripts/error_analysis.py code eval/laya-x.jsonl --out eval/coding-2026Q4-tranche-01.jsonl` → 10 coded records; machine tallies match the counts listed in §5.
3. `python3 scripts/error_analysis.py report --tranche eval/coding-2026Q4-tranche-01.jsonl` → TSV with rank = occurrences×mean_harm; rows reconcile with §5 counts; open_signals appendix present.
4. `add-cases --dry-run` on a tranche with one test record marked `resolution:"fixed"` → valid case row (id/kind/title/verdictText/expected_band∈{high,mid,low}); re-run dedups; row satisfies `run_eval.py`'s case contract (scoreable, never SKIP).
5. Sampling determinism proven by test; `code` re-run proven to preserve human sections by test.
6. `git diff --stat` limited to the table above; `scripts/**` touched → PR carries the protected-path declaration (base-commit recheck in CI runs `check_pr_policy.py` from BASE).

## Assumptions

- Harm rubric H0-H3 as specified is the machine default; human override always wins (boring choice: observable consequences, no invented severity scale).
- Emitted cases get bands from the frozen `TRACE_BANDS` map; first-tranche verification against the live judge is an operator step, not a blocker for this PR (cases are inert until appended to `eval/cases.jsonl`).
- `eval/cases.jsonl` is not appended in this PR: no failure in laya-x is confirmed fixed yet (that's operator knowledge); `add-cases` is proven via dry-run + test fixture. The deliverable is "addable", which the tooling + documented rule satisfy.
- Script tests run with plain `python3` (no Makefile/CI change — Makefile is protected; the `test_check_pr_policy.py` precedent shows plain-python3 script tests are accepted practice).
- The first tranche's human pass is done by the implementer acting as first coder (LLM coder), recorded as `coder: "machine+llm-pass"`; human coders replace/augment per §"what still needs human coders".

## Scope

- `scripts/error_analysis.py`
- `scripts/test_error_analysis.py`
- `docs/error-analysis.md`
- `docs/ops-quarterly.md`
- `docs/usage-examples.md`
- `eval/coding-2026Q4-tranche-01.jsonl`
- `eval/error-analysis-report-*.tsv`

## Protected paths declared

- `scripts/**`

## Acceptance criteria

- `python3 scripts/test_error_analysis.py` exits 0: taxonomy drift guard vs event.rs, coding rules, sampling determinism, report math, human-section preservation, add-cases shape+dedup all green (stdlib unittest, no network).
- `error_analysis.py code eval/laya-x.jsonl` produces a 10-record tranche whose machine tallies reconcile with the committed export: 42 escalation packet rows (budget_cap 39, security_finding 2, outcome_regression 1), 13 agent_run_failed events (agent 6, ci 4, infrastructure 3), 2 escalated events, 1 outcome_regression event, states Merged×4/Escalated×3/Received×1/AwaitingMerge×1/Planning×1.
- `error_analysis.py report` emits a frequency×harm TSV (occurrences, records, mean_harm, sum_harm, rank=occurrences×mean_harm, record ids) saved as eval/error-analysis-report-<utcstamp>.tsv, plus an open-signals worklist appendix.
- `add-cases` on a tranche record marked resolution:"fixed" emits a case row with id/source/kind/title/verdictText/expected_band∈{high,mid,low}; duplicate ids are deduped; emitted rows satisfy run_eval.py's case contract (own expected_band → scored, never SKIP) with no change to run_eval.py.
- Sampling is deterministic: same seed+files → identical sample (pinned by test); population smaller than n → all records.
- docs/error-analysis.md documents the quarterly routine: sampling, three-pass open/axial coding, crosswalk to EscalationReason/FailureKind/13A §7 (incl. enum-vs-packet-reason distinction and the human-only 13A rows), harm rubric, frequency×harm ranking, fixed-failure→cases.jsonl rule with dated band-calibration note, and an explicit 'what still needs human coders' section; docs/ops-quarterly.md links it with a quarterly checklist item.
- Change surface is limited to the declared scope: no edits to run_eval.py, judge_openjev.py, eval/cases.jsonl, Makefile, compose.yaml, docs/specs/**, or crates/**; PR declares the scripts/** protected-path touch for the base-commit recheck.

## Scope extension (approved drift)

- `pr-assets/error-analysis/routine.svg`

