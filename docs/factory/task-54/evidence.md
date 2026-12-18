<!-- factory task 54 · plan-hash 5aee0ae743e2a85dbf685992f46a3bf0738bc040e5ba75fb38592915c3a83a28 -->

# Implementation evidence

## Evidence

All run from /work at HEAD 8abc7d4 (git status --porcelain empty). (1) python3 scripts/test_instrument_pinning.py -> 'Ran 14 tests in 0.003s / OK', exit 0 — sha determinism/text-sensitivity/dict-key-order-insensitivity/list-order-sensitivity; both scripts' shas DERIVED (independently recomputed) and the judge sha moves when ONE criterion is reworded; version regex ^v\d+-\d{4}-\d{2}-\d{2}$; exact TSV_COLUMNS order; tsv_row pin positions + fail-soft pinning + post-hoc rank_score last; run_cases through monkeypatched fakes: header once after the gate, pins on in-band PASS and out-of-band FAIL (drift marker last), malformed-JSONL line unpinned. (2) python3 scripts/test_check_pr_policy.py -> 'Ran 18 tests / OK', exit 0. (3) python3 scripts/run_eval.py fixtures -> 'fixtures: 5 fixture(s), 0 failure(s)' exit 0; run_eval.py env -> 'env: 0 failure(s)' exit 0; both byte-identical (diff empty) to the same commands run from a git-archive extraction of base f5869e2. (4) python3 scripts/run_eval.py cases --base-url http://127.0.0.1:1/v1 -> 'cases: FAIL — OpenJev endpoint unreachable ... Connection refused', exit 2, no instrument header before the gate. (5) python3 scripts/judge_openjev.py --help -> usage, exit 0. (6) judge main() smoke: monkeypatched http_get_json/http_post_json + temp dataset + OPENJEV_MODEL=TestModel + --post-hoc -> exit 0; stdout header 'task_id repo tier state model instructions_sha rubric_version quality plan_accuracy regression_risk verdict rationale rank_score'; row 't-smoke discordmod 3 Merged TestModel 26f4d07b32facac1a5606b55e405b66e8972b9393f679e538b5668a569b52c94 v1-2026-12-16 10 8.75 10 good openjev: ... 9.583'; stderr 'judge: decision model TestModel up at http://fake.invalid/v1 (rubric v1-2026-12-16, instructions_sha 26f4d07b...94)' + 'judge: 1 task(s) rubric v1-2026-12-16 -> <report>'; report file identical to stdout (deleted after, gitignored anyway); in-script assertions confirmed the posted payload's server_instructions == RUBRIC_INSTRUCTIONS and questions == QUESTIONS (sha covers exactly what is sent). A fail-soft variant (post raising) still pinned model/sha/version on the blank-score row with rationale '[judge request failed: ...]'. (7) git diff f5869e2..HEAD touches exactly the 5 plan-scope paths + pr-assets/instrument-pinning/instrument-pinning.svg (well-formed XML) + 2 factory-owned record docs; nothing else. (8) Trilium (via MCP): factory-docs/docs/usage-examples.md (QXMIOZ0QhXxh) and factory-docs/onboarding/discordmod.md (6RrqjTr7NH69) both contain the G6 pin/cross-version text. WOULD NOT CATCH: the live endpoint's reply contract — 192.168.0.126:8088 socket-times out from this sandbox, so no real make judge/live-cases run was possible (fakes prove wiring and line shape, not endpoint behavior, which this task does not change); out-of-repo positional consumers of the judge TSV (grep-verified none in-repo — only prose mentions in docs/m5-exit-runs.md and docs/onboarding/discordmod.md); and this run changed no code (it verified the committed state).

## Risk

Informational-only, non-gating surface: judge scores never gate a factory run. Worst case is cosmetic-to-mildly-breaking output changes — the judge TSV gains three columns after 'state' (an out-of-repo script reading judge reports by column index would misread; none exists in-repo) and cases log lines gain a pin suffix (end-of-line-anchored log greps break; the drift marker keeps its last position). No runtime, policy, CI, or fail-soft-gate behavior changes (gate exit 2 re-verified).

## How to revert

No feature flag exists (unconditional code+docs). 'git revert c085d89' on factory/task-54 reverts the entire implementation (both scripts, the new test, both docs, the pr-assets SVG); be5cf17 and 8abc7d4 touch only factory-owned docs/factory/task-54/ record docs. Equivalent: reset the branch to base f5869e2. The Trilium doc mirrors self-heal on the next host sync-trilium run (git is canonical for factory-docs/).

## Visual evidence

```mermaid
flowchart LR
  A[instrument text<br/>RUBRIC_INSTRUCTIONS + QUESTIONS<br/>SERVER_INSTRUCTIONS + PROBE_INSTRUCTIONS] -->|sha256 at import| B[INSTRUCTIONS_SHA]
  A -->|deliberate edit + dated line| C[RUBRIC_VERSION bump]
  B --> D[judge TSV columns]
  C --> D
  M[model id] --> D
  B --> E[cases log lines + header]
  C --> E
  M --> E
```

