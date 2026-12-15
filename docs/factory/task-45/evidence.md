<!-- factory task 45 · plan-hash 14f9dec9badf7de01fefeb123318beebf7149a52043a5a331ad2bbda063df9c4 -->

# Implementation evidence

## Evidence

Green: `python3 scripts/test_judge_openjev.py` -> 'Ran 5 tests ... OK' exit 0. Red-first: `git show 821c6fa^:scripts/judge_openjev.py` into /tmp/g1red with the same test file -> 'Ran 5 tests ... FAILED (failures=2, errors=2)': digest test prints final_state='Merged' + outcome_regressions with G1-LEAK-MARKER present; instructions test prints 'outcome_regressions in the record is the ground-truth label.'; 2 errors = build_payload absent pre-fix. Collateral: `python3 scripts/test_check_pr_policy.py` -> 'Ran 18 tests ... OK' exit 0; `python3 -m py_compile scripts/judge_openjev.py scripts/run_eval.py` -> COMPILE_OK; import check -> IMPORT_OK True (run_eval's resolve_api_key intact). Live: OPENJEV_API_KEY from /home/factory/factory/.env, `python3 /tmp/g1pre/scripts/judge_openjev.py /work/eval/laya-x.jsonl` 22:46:53-22:47:05Z exit 0 'judge: 10 task(s) -> /tmp/g1pre/eval/judge-report-20261215T224653Z.tsv'; fixed judge 22:48:13-22:48:25Z exit 0 '10 task(s) -> /work/eval/judge-report-20261215T224813Z.tsv'; diff vs earlier same-day TSVs 013157Z/021926Z: identical (deterministic model; earlier pair confirmed with-label/without-label). Deltas computed per task: mean |delta| quality 2.24 / plan_accuracy 1.02 / regression_risk 1.24, 3 verdict flips, task 7 reg_risk 2.848->0.12375, Merged quality mean 7.489->5.022, mean conf 0.509->0.353 (n=30 each side). Diff scope: 821c6fa code changes = exactly the two scripts; no TSVs tracked (git status --ignored shows reports '!!' ignored). Would not catch: the tests pin payload/instrument shape, not model scoring behavior or judge-human alignment (G2 open); n=10 single paired run measures leakage direction only; the new test has no CI wiring (plain python3, per plan assumption 6).

## Risk

Blast radius is measurement-side only: the judge is informational and never gates a factory run (docstring + M3 post-hoc design), no code parses judge-report TSVs (verified by grep), and the export side still emits both labels. Worst case: systematic quality-score inflation disappears (Merged mean 7.49->5.02 observed), so any dashboard comparing scores across the fix boundary sees a step change; the quality question's 'final state' wording (kept per plan assumption 3) now reads process evidence only.

## How to revert

git revert 821c6fa (single code commit, scripts-only: judge_openjev.py + test_judge_openjev.py) restores labels to the judge input; no config flip or feature flag exists. The staged pr-assets SVG copy can be dropped with git rm --cached if unwanted.

## Visual evidence

```mermaid
flowchart LR
  subgraph export["eval/laya-x.jsonl record"]
    ev["evidence: events, findings, verdicts, escalations, plan_versions, runs, prompt, tier"]
    lab["labels: state, outcome_regressions[]"]
  end
  ev --> D[build_digest]
  D --> P["systemone payload (judge input)"]
  P --> J[OpenJev decision model]
  J --> R["TSV report row (+ state column, scores, rationale)"]
  lab -.->|"stays OUT of judge input (G1)"| X[/excluded/]
  lab -->|"evaluation target"| R
  lab -->|"PR comparison + future G2 alignment"| C[with/without delta analysis]
```

![Before/after judge input + live paired-run results (committed at 821c6fa; identical copy staged at pr-assets/g1-judge-label-leak/ for the embed step)](https://github.com/Ajohnson-1/factory/raw/factory/task-45/docs/factory/task-45/images/g1-judge-label-leak.svg)

