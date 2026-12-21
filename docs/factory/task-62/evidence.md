<!-- factory task 62 · plan-hash f1e0a23b23e13d5aa1ce2e152bddee89b6bc8a08d1462e0fb0d0bd7da18b9bcc -->

# Implementation evidence

## Evidence

1) python3 scripts/test_judge_openjev.py -> 'Ran 20 tests in 0.012s / OK', exit 0, offline (all HTTP seams stubbed; 12ms runtime proves no endpoint contact). 2) python3 scripts/judge_openjev.py --help -> exit 0, shows '--confidence-threshold FLOAT ... (default 0.5; report routing for human review only, never gating)'. 3) --confidence-threshold 1.5 -> 'error: argument --confidence-threshold: --confidence-threshold must be within [0, 1] (got 1.5)' exit 2; -0.1 and abc also exit 2 (nan pinned in tests). 4) Throwaway stubbed fixture run (2 records, /tmp): report file contained TSV with min_conf/flagged (0.09/yes), blank line, '# --- spot-check: low-confidence records for human review (min_conf < 0.5) ---' section with rows labeled regressed/clean, '# flag summary: 2/2 records flagged (tau=0.5); flagged outcome labels: 1 regressed, 1 clean, 0 unlabeled', '# flag precision (regressed / (regressed + clean) among flagged): 0.5'; stdout pure TSV; stderr 'judge: 2 task(s) -> ... (2 flagged low-conf, tau=0.5)'; main() exit 0. 5) cd scripts && python3 -c 'import run_eval, judge_openjev' -> OK, resolve_api_key callable, main params (argv, report_dir). 6) git diff --stat f5869e2..HEAD -> 8 files, all within declared scope (scripts/judge_openjev.py, scripts/test_judge_openjev.py, Makefile, docs/usage-examples.md, pr-assets/judge-confidence-routing/spot-check-routing.svg, factory-owned docs/factory/task-62/*); git status --porcelain empty. Would NOT catch: live-endpoint behavior (egress to 192.168.0.126:8088 impossible from this container — operator-side per plan, reachability gate test-pinned instead); external non-repo consumers parsing the TSV positionally past column 8 (none in-repo; plan assumption 4).

## Risk

Report-only change confined to the operator-side judge script: worst case an external consumer parsing judge-report TSV positionally past the verdict column breaks (none in-repo; reports are gitignored runtime artifacts, operators re-derive columns by header). No factory runtime path touched — flags are report text, exit codes and the reachability gate unchanged, no CLI/store/daemon calls added. Flag semantics conservative: missing confidence renders '?' rather than silently passing.

## How to revert

git revert 48e6512 on factory/task-62 (the self-contained implementation commit; a6ecbb5 touches only factory-owned record docs). No config flags, feature flags, or runtime state involved.

## Visual evidence

```mermaid
flowchart LR
  A[answers + confidence] --> B[parse_answers: confidences, min_conf]
  B --> C{min_conf < tau?}
  C -- yes --> D[flagged=yes row]
  C -- no --> E[flagged=no row]
  C -- none --> F[flagged='?' row]
  D --> G[report .tsv body]
  E --> G
  F --> G
  G --> H["# spot-check section: flagged rows + outcome labels + precision line"]
```

![Committed spot-check-routing visual (duplicate of the approved-drift pr-assets/judge-confidence-routing/spot-check-routing.svg).](https://github.com/Ajohnson-1/factory/raw/factory/task-62/docs/factory/task-62/images/spot-check-routing.svg)

