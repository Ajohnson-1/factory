<!-- factory task 58 · plan-hash 61c123047f2b0203feee905599009ededfaeefeda90ffa9a300a0025176f6f35 -->

# Implementation evidence

## Evidence

Ran in the task container: (1) python3 scripts/test_check_process.py -> 'Ran 30 tests in 0.042s / OK', exit 0. (2) Corpus pin: python3 scripts/check_process.py trajectory eval/laya-x.jsonl -> exit 0, 'trajectory: 10 records — 10 PASS / 0 FAIL'; zero false FAILs on the known-good corpus; soft flags fire as designed (planner_run_unrecorded x10, presence-SKIP notes on Received/Planning/AwaitingMerge records). (3) python3 scripts/check_process.py traces eval/laya-x.jsonl (no --traces-dir) -> exit 0, 'traces: 42 runs — 0 PASS / 0 FAIL / 42 SKIP', 35 notes citing the 12A §2 export-ships-paths-only contract, 4 pr-agent runs SKIP as N/A. (4) all mode + --report /tmp/v4.tsv -> exit 0; header = the 12 declared columns; 52 rows, 0 missing rules_version; exit 1 exercised by unit test (failing record) and exit 2 by missing/empty-dataset tests. (5) grep -c outcome_regressions scripts/check_process.py -> 0; git status --short -> exactly the three deliverable paths, no tracked file modified. (6) CLI smoke from /tmp works; invalid mode -> argparse exit 2. Commit attempts (the blocker): git add / git hash-object -w -> 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects'; eval commit.draft()+take()+commit() -> 'git apply write blob: Could not create named temp file in .../objects'; /proc/self/uid_map = '0 100000 65536', CapEff 0000000000000000; all 259 objects fanout dirs + objects/pack + refs/heads/factory/ owned 1000:996 mode 755 (touch -> EACCES). Would NOT catch: trace-audit behavior against real trace bodies (none exist off-host — 12A §2; audits were exercised on synthetic write_trace-format fixtures), and rule-set drift against future corpora beyond today's 10 records (the corpus pin is a point-in-time regression gate).

## Risk

Nothing shipped: no commit, no push, no PR — the branch tip is unchanged (f5869e2). The script itself is diagnostic-only (operator-run, not wired into CI, factory-verify, the judge, or the weekly scan) and touches no Rust surface, so even once committed the worst case is a misleading process report until PROCESS_RULES_VERSION is bumped; no state-machine, store, or judge impact by construction.

## How to revert

Nothing to revert — no commit was made (git status shows only the three untracked deliverables; deleting them or leaving them is inert). If a re-provisioned container commits per the recipe in Trilium note utMb9gUYd9hB: git revert of that single factory(task-58) commit, or delete scripts/check_process.py + scripts/test_check_process.py — no other code references them.

## Visual evidence

```mermaid
graph LR
  E["factory export laya<br/>events[] · runs[] · state"] --> C["scripts/check_process.py<br/>rules g8-process-rules-v1"]
  T[("trace corpus<br/>--traces-dir (optional, 12A §2 paths-only)")] --> C
  C -->|"T1-T24 genesis·order·presence·consumption"| P["per-record trajectory verdict<br/>PASS / FAIL / presence-SKIP in-flight"]
  C -->|"A1-A8 invented·args·forbidden·rejected + soft flags"| R["per-run verdict<br/>PASS / FAIL / SKIP (pr-agent = N/A)"]
  P --> O["stdout + exit 0/1/2<br/>optional --report TSV (rules_version pinned per row)"]
  R --> O
  J["judge_openjev.py — outcome axis<br/>untouched"] -.-> J2[("eval/judge-report-*.tsv")]
```

