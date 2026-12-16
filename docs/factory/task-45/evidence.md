<!-- factory task 45 · plan-hash 6fa10b59df34d985764b7c218a83c0967478bc556a4c9b9c5d092e8561d14c9e -->

# Implementation evidence

## Evidence

All commands run this session in /work. (1) Green: `python3 scripts/test_judge_openjev.py` -> 'Ran 5 tests in 0.001s / OK', exit 0. (2) Red-first: `git show feaa3bc:scripts/judge_openjev.py > /tmp/g1red/scripts/judge_openjev.py` + same test file -> 'Ran 5 tests / FAILED (failures=2, errors=2)', exit 1; digest failure prints the pre-fix digest containing final_state='Merged' and outcome_regressions with 'G1-LEAK-MARKER'; instructions failure prints '...outcome_regressions in the record is the ground-truth label.'; 2 errors = AttributeError build_payload absent pre-fix. (3) Collateral: `python3 scripts/test_check_pr_policy.py` -> 'Ran 18 tests / OK' exit 0; `python3 -m py_compile scripts/judge_openjev.py scripts/run_eval.py` -> COMPILE_OK; `python3 -c 'import judge_openjev, run_eval; print(callable(run_eval.resolve_api_key))'` -> IMPORT_OK True. (4) Endpoint probe: GET /v1/models with Bearer key -> HTTP OK, OpenJev-Flash-9B-MLX served. (5) Live pair: OPENJEV_API_KEY from /home/factory/factory/.env; `python3 /tmp/g1pre/scripts/judge_openjev.py /work/eval/laya-x.jsonl` (pre-fix) exit 0 'judge: 10 task(s) -> /tmp/g1pre/eval/judge-report-20261216T031935Z.tsv'; `python3 scripts/judge_openjev.py /work/eval/laya-x.jsonl` exit 0 '10 task(s) -> /work/eval/judge-report-20261216T031947Z.tsv'; python delta analysis -> mean|delta| quality 2.244 / plan_accuracy 1.019 / regression_risk 1.239, 3 verdict flips, task7 reg_risk 2.848->0.12375, Merged quality mean 7.489->5.022, mean conf 0.509->0.353; cross-day check: today-with-label == judge-report-20261215T013157Z.tsv IDENTICAL, today-without-label == judge-report-20261215T224813Z.tsv IDENTICAL. (6) Scope: `git diff --stat feaa3bc..HEAD -- scripts/` -> exactly judge_openjev.py (34 lines) + test_judge_openjev.py (144 new); `git diff feaa3bc..HEAD -- scripts/run_eval.py` -> 0 lines; `git ls-files | grep judge-report` -> none; `git status --porcelain --ignored` -> TSVs '!!' ignored (.gitignore:22); worktree clean. (7) Merge safety: temp clone of the branch + `git merge origin/master` -> clean, research/ai-evals-course-gap-report-2026-12-14.md present (273 lines restored from master side), scripts untouched. Would NOT catch: these checks pin payload/instrument shape and leak absence, not model scoring behavior or judge-human alignment (G2 open); the live runs exercise the endpoint path, but a future server-side model change could shift scores without any code change; no CI wiring for the new test file (plain python3, plan assumption 6).

## Risk

Measurement-side only: the judge is informational and never gates a factory run; no code parses judge-report TSVs (verified by grep, git ls-files); export side still emits both labels. Worst case if shipped: systematic quality-score inflation disappears (observed Merged mean 7.489->5.022), so any dashboard comparing scores across the fix boundary sees a step change; the quality question's 'final state' wording (kept per plan assumption 3) now reads process evidence only; 3 of 10 verdicts would flip vs the with-label instrument on this dataset.

## How to revert

git revert 821c6fa (the single code commit: judge_openjev.py + test_judge_openjev.py) restores the labels to the judge input; no config flip or feature flag exists. The pr-assets/docs SVG copies can be dropped with git rm if unwanted.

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

![Before/after judge input + live paired-run results (identical copy committed at pr-assets/g1-judge-label-leak/g1-judge-label-leak.svg for the embed step)](https://github.com/Ajohnson-1/factory/raw/factory/task-45/docs/factory/task-45/images/g1-judge-label-leak.svg)

