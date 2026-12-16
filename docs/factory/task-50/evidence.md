<!-- factory task 50 · plan-hash cfec22bb7d017e059ec54b60e7806a8134723fc29a75a46978e2089cc37b1aa5 -->

# Implementation evidence

## Evidence

1) python3 scripts/test_error_analysis.py → 'Ran 21 tests in 0.048s / OK', exit 0 (stdlib, no network). 2) Independent re-tally of eval/laya-x.jsonl via python: 42 escalation packet rows {budget_cap:39, security_finding:2, outcome_regression:1}; 2 escalated events {security_finding:2}; 13 agent_run_failed {agent:6, ci:4, infrastructure:3}; 1 outcome_regression event (task 7, Merged); states {Merged:4, Escalated:3, Received:1, AwaitingMerge:1, Planning:1} — tranche machine tallies and report rows match all of these (report: packet:budget_cap occ=39, failure:agent 6, failure:ci 4, failure:infrastructure 3, event:escalated:security_finding 2, outcome:regression 1, 13A:1 1). 3) Report TSV: rank column = occurrences×mean_harm (top row packet:budget_cap 39×2.00=78.0), record_ids present, '# open_signals worklist' appendix lists every unresolved signal + human notes for all 10 records. 4) add-cases: copied tranche, marked task 7 resolution:'fixed' → --dry-run printed 'trace-7-laya-x kind=TRACE:outcome:regression band=high' with verdictText = the outcome_regression summary verbatim; --append to a scratch copy of cases.jsonl: first run 'appended 1 case(s) (0 duplicate id(s) skipped)', second run 'appended 0 (1 duplicate id(s) skipped)', grep count for the id = 1; eval/cases.jsonl untouched (0 trace- lines). 5) code re-run preservation: injected human notes/codes/harm_override/resolution into a scratch tranche, re-ran 'code eval/laya-x.jsonl --out <copy>' → assert passed (human section + resolution preserved). 6) git status/diff --stat: only the 7 declared-scope files + pr-assets visual; HEAD=feaa3bc on factory/task-50, index sane after the failed add attempt. Would-not-catch: no live OpenJev scoring of TRACE:* bands (operator step, marked pending in the doc); the human pass is LLM-coded by one coder (no κ, stated in doc); the ~90 additional exports needed for the course's 100-trace floor are not in the repo; orchestrator-side commit_all/push/PR behavior is exercised by the factory, not by me.

## Risk

Scripts/docs/eval-artifacts only: no crates/, CI, Makefile, compose, or eval/cases.jsonl changes, so the weekly drift scan and PR gates are behaviorally unchanged. Worst case: the coding rules mis-code future tranches (bounded by the drift-guard test, human codes/harm overrides in the tranche, and the doc's human-coder requirements), or an operator emits a TRACE case whose band mis-scores against the live judge (cases are inert until appended; band calibration is a documented pending operator step).

## How to revert

Single revert of the orchestrator commit on factory/task-50 (git revert <sha> on the branch, or drop the branch before merge); no feature flags, no runtime wiring — the tooling is invoked manually per docs/error-analysis.md.

## Visual evidence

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

