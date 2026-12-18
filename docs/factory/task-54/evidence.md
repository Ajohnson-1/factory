<!-- factory task 54 · plan-hash 5aee0ae743e2a85dbf685992f46a3bf0738bc040e5ba75fb38592915c3a83a28 -->

# Implementation evidence

## Evidence

Ran from /work at HEAD be5cf17 (tree clean, `git status --porcelain` empty): (1) `python3 scripts/test_instrument_pinning.py` -> 'Ran 14 tests in 0.002s / OK', exit 0 — covers sha determinism/text-sensitivity/sort_keys/list-order, derived-not-hardcoded sha, one-criterion-edit moves the sha, version regex, exact TSV_COLUMNS order, tsv_row pin positions, fail-soft row pinning, post_hoc rank_score last, run_cases header+per-line pins through monkeypatched fakes (PASS in-band, FAIL out-of-band with drift marker last, malformed JSONL line unpinned). (2) `python3 scripts/test_check_pr_policy.py` -> 'Ran 18 tests in 0.422s / OK', exit 0. (3) `python3 scripts/run_eval.py fixtures` -> 5x 'fixtures: PASS', 'fixtures: 5 fixture(s), 0 failure(s)', exit 0; `python3 scripts/run_eval.py env` -> 'env: 0 failure(s)', exit 0 (the 'SKIP runner-image — docker CLI not in this container' line is pre-existing sandbox behavior); `git show c085d89 -- scripts/run_eval.py` confirms the diff is confined to docstring/import/constants/run_cases — fixtures/env code paths untouched. (4) `python3 scripts/judge_openjev.py --help` exit 0; synthesized header+row printed: 'task_id repo tier state model instructions_sha rubric_version quality plan_accuracy regression_risk verdict rationale' / 'task-1 discordmod 3 Merged OpenJev-Flash-9B-MLX 26f4d07b32facac1a5606b55e405b66e8972b9393f679e538b5668a569b52c94 v1-2026-12-16 8 7 9 good openjev: quality=8/10 | verdict=good'. (5) Live endpoint probe to http://192.168.0.126:8088/v1/models -> URLError timed out (unreachable from sandbox, as the plan anticipated); fail-soft demo `python3 scripts/judge_openjev.py eval/laya-x.jsonl` -> stderr 'error: OpenJev endpoint unreachable at http://192.168.0.126:8088/v1/models: <urlopen error timed out> ... check the omlx server (192.168.0.126:8088) and OPENJEV_API_KEY', exit 2, and no eval/judge-report-*.tsv exists afterwards (gate fires before any write). (6) sync-trilium step: the script cannot run in this container (no docker CLI, no ~/.omp/agent/mcp.json token file, no TRILIUM_ETAPI_TOKEN), so its end state was verified via Trilium MCP instead: factory-docs/docs/usage-examples.md (note QXMIOZ0QhXxh) contains the G6 paragraph including '**Cross-version rule:**', and factory-docs/onboarding/discordmod.md (note 6RrqjTr7NH69) contains 'Every report pins the instrument — model, instructions_sha (sha256 of the rubric text + questions), and rubric_version columns ... (gap G6)'. What these checks would NOT catch: anything requiring the live decision-model endpoint (192.168.0.126:8088 unreachable from the sandbox) — real /systemone wire behavior under the new code path and in-container `make judge`/`make eval` runs are unexercised; the TSV layout change is only exercised through tsv_row synthesis and fakes, and the PR-body 'Protected paths: scripts/**' marker is a factory PR-step obligation, not verifiable here.

## Risk

Worst case is cosmetic-to-mildly-breaking output changes on informational, non-gating surfaces: judge TSV gains three columns after `state` (grep-verified no mechanical consumer exists in-repo — only prose mentions in docs/m5-exit-runs.md and docs/onboarding/discordmod.md) and run_eval cases lines gain a pin suffix (end-of-line-anchored log greps would break; the drift marker keeps its last position). No runtime, policy, or gating behavior changes; both scripts fail-soft identically when the endpoint is unreachable.

## How to revert

`git revert be5cf17 c085d89` on factory/task-54 (or reset the branch to f5869e2) — the pinning is unconditional code+docs with no feature flag; the Trilium doc mirrors self-heal on the next host sync-trilium run since git is canonical for factory-docs/.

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

