<!-- factory task 54 · plan-hash 39090b2cef2ad6239444b89af2c2b19304d3b74b296b3b2d292e4ad299d61498 -->

# Implementation evidence

## Evidence

Ran in the task container: `python3 scripts/test_instrument_pinning.py` → 'Ran 14 tests in 0.002s ... OK' exit 0 (sha derivation/drift-sensitivity, exact TSV_COLUMNS order, tsv_row positions + fail-soft pinning + post-hoc rank_score last, run_cases header+pins via monkeypatched fakes, drift marker last, malformed line unpinned). `python3 scripts/test_check_pr_policy.py` → 'Ran 18 tests ... OK' (protected judge untouched). `python3 scripts/run_eval.py fixtures` → '5 fixture(s), 0 failure(s)'; `run_eval.py env` → 'env: 0 failure(s)' (both identical to pre-change). `run_eval.py cases --base-url http://127.0.0.1:1/v1` → 'cases: FAIL — OpenJev endpoint unreachable ...' exit 2 (fail-soft gate unchanged, no header before gate). `judge_openjev.py --help` exit 0. Judge main() smoke through fakes: exit 0, header 'task_id repo tier state model instructions_sha rubric_version quality plan_accuracy regression_risk verdict rationale rank_score', row 't-1 discordmod 3 Merged TestModel 26f4d07b32facac1a5606b55e405b66e8972b9393f679e538b5668a569b52c94 v1-2026-12-16 10 8.75 10 good ... 9.583', stderr 'judge: decision model TestModel up at http://fake/v1 (rubric v1-2026-12-16, instructions_sha 26f4d07b...94)' + 'judge: 1 task(s) rubric v1-2026-12-16 -> eval/judge-report-<stamp>.tsv'; report file identical (temp deleted). Blocker: `git add` → 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects'; eval commit bridge (6 paths, 452 lines selected) → 'git apply write blob: Could not create named temp file in .../objects'; `git hash-object -w` → same; uid_map '0 100000 65536', CapEff 0. Final state: git status --porcelain = exactly 4 M + 2 ?? paths, git diff --cached empty, no *.lock. Would NOT catch: live-endpoint behavior (192.168.0.126:8088 unreachable from sandbox — fakes prove wiring/line shape, not the endpoint reply contract, which this task does not change); no mechanical judge-TSV consumer exists to verify against (grep-verified repo-wide per plan).

## Risk

Output-format-only change to two operator-side informational scripts; scores, fail-soft ladder, and exit codes unchanged. Worst case: external position-based parsers of judge-report-*.tsv misread the 12-column layout (3 columns inserted after state; no mechanical consumer exists in-repo — grep-verified), or log greps keyed on the old cases-line suffix miss the appended pins (line prefixes unchanged). A future silent instrument edit without a version bump would split trend data — mitigated by the contract tests (regex + derivation + drift-sensitivity) and the dated bump register.

## How to revert

No commit exists yet (blocked): factory discards the worktree diff or resets branch factory/task-54 to f5869e2. After the drive's host-side commit: `git revert <factory(task-54) commit>` on the branch (factory owns branch/PR/merge; never revert via the task container). No feature flag or config flip exists for this change.

## Visual evidence

```mermaid
flowchart LR
  A["FIXED instrument text<br/>judge: RUBRIC_INSTRUCTIONS + QUESTIONS<br/>eval: SERVER_INSTRUCTIONS + PROBE_INSTRUCTIONS"] -->|sha256 at import, never stored| B["INSTRUCTIONS_SHA"]
  A -->|deliberate edit + dated line| C["RUBRIC_VERSION<br/>v1-2026-12-16"]
  M["model id"] --> D
  B --> D["judge TSV report<br/>...state model instructions_sha rubric_version quality...<br/>fail-soft rows pinned too; rank_score last"]
  C --> D
  B --> E["cases log lines<br/>instrument header per run + pins on every<br/>PASS/FAIL/SKIP line; JUDGE DRIFT marker last"]
  C --> E
  M --> E
```

