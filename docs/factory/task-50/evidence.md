<!-- factory task 50 · plan-hash 0072f8447a7e86102b40c4b48d8d54e7242ce24909f36135049f2fcd4bcac35e -->

# Implementation evidence

## Evidence

Run this session: (1) `python3 scripts/test_error_analysis.py` → 'Ran 21 tests in 0.047s / OK', exit 0 — covers taxonomy drift guard (3 tests parsing crates/factory-core/src/event.rs), coding rules (infra+packet→13A:6 harm2, OutcomeRegression→harm3 deduped, interrupted-streak→signal not failure, unknown vocabulary no crash), sampling determinism (same seed identical; n>population→all; task-id collision across exports), report math, human-section preservation on code re-run, add-cases shape+dedup+band∈{high,mid,low}+run_eval.case_content consumption. (2) Independent tally of eval/laya-x.jsonl: 10 records; packet rows 42 {budget_cap:39, security_finding:2, outcome_regression:1}; agent_run_failed 13 {agent:6, ci:4, infrastructure:3}; escalated events 2 {security_finding:2}; outcome_regression event+table row on task 7 (Merged); states Merged×4/Escalated×3/Received×1/AwaitingMerge×1/Planning×1. `error_analysis.py code eval/laya-x.jsonl --out <tmp>` → 10 coded records with identical machine tallies; machine sections diff vs committed tranche: NONE. (3) `error_analysis.py report --tranche eval/coding-2026Q4-tranche-01.jsonl --out <tmp>` → TSV columns code/occurrences/records/mean_harm/sum_harm/rank/record_ids (e.g. packet:budget_cap 39/6/2.00/12.0/rank 78.0) + open_signals worklist appendix; diff of committed report vs regeneration (cols 1-7): identical. (4) add-cases on fixture with task 7 resolution:'fixed' → row id=trace-7-laya-x kind=TRACE:outcome:regression band=high with verbatim verdictText; `--append` re-run → 'appended 0 case(s) (1 duplicate id(s) skipped)', file stays 1 line. (5) `sample --seed 3 --n 4` twice → cmp identical ('SAMPLE DETERMINISTIC (live)'). (6) `git diff --stat feaa3bc..503d30d` → 10 files, all in declared scope + approved pr-assets drift + factory-owned docs/factory/task-50 records; no run_eval.py/judge_openjev.py/cases.jsonl/Makefile/compose.yaml/specs/crates edits. Not caught: live OpenJev scoring of TRACE:* bands (calibration is an explicitly pending operator step; cases inert until appended), human-coding judgment quality beyond recorded notes, and event.rs semantic changes beyond the enum-variant lists the drift guard parses.

## Risk

Additive-only change: new scripts, docs, and eval artifacts; no factory runtime code, run_eval.py, or cases.jsonl modified. Worst case if shipped: a mis-coded tranche artifact misleads a future quarterly prioritization, or the frozen TRACE_BANDS map assigns a wrong band to cases a later operator appends to eval/cases.jsonl (inert until then; first-tranche band calibration is documented as pending).

## How to revert

git revert 503d30d on factory/task-50 — single commit, removes all added files; no runtime behavior or config flag to flip.

## Visual evidence

```mermaid
graph TD; A[factory export laya] --> B[sample: seeded deterministic]; B --> C[code: machine coding + open signals]; C --> D[human open/axial coding in tranche]; D --> E[report: frequency x harm table]; E --> F[prioritize fixes: top of table]; D --> G{failure confirmed fixed?}; G -- yes --> H[add-cases -> eval/cases.jsonl]; H --> I[weekly make eval scores new cases]
```

