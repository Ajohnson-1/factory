<!-- factory task 54 · plan-hash 5aee0ae743e2a85dbf685992f46a3bf0738bc040e5ba75fb38592915c3a83a28 -->

# Implementation evidence

## Evidence

python3 scripts/test_instrument_pinning.py -> 'Ran 14 tests in 0.002s / OK', exit 0. python3 scripts/test_check_pr_policy.py -> 'Ran 18 tests in 0.433s / OK', exit 0. python3 scripts/run_eval.py fixtures -> 'fixtures: 5 fixture(s), 0 failure(s)' exit 0; python3 scripts/run_eval.py env -> 'env: 0 failure(s)' exit 0 (fixtures/env modes untouched by the diff). python3 scripts/judge_openjev.py --help -> usage printed, exit 0. Live endpoint 192.168.0.126:8088 unreachable from sandbox (/dev/tcp probe fails), so no live 'make judge'/cases run; offline evidence is the unit tests plus synthesized row sample (header task_id/repo/tier/state/model/instructions_sha/rubric_version/quality/plan_accuracy/regression_risk/verdict/rationale; row pins OpenJev-Flash-9B-MLX / 26f4d07b…c94 / v1-2026-12-16). Trilium mirror: edit_note_content on QXMIOZ0QhXxh (usage-examples.md) and 6RrqjTr7NH69 (onboarding/discordmod.md), both returned content containing the new pin text. Would NOT catch: whether the live endpoint returns typed scores that the pinned columns actually carry (endpoint unreachable here); anything about the PR-body 'Protected paths: scripts/**' marker (factory-owned step, not yet made).

## Risk

Informational-only surface: judge scores never gate a factory run, so worst case is operator-facing. Two real vectors: (1) TSV column shift breaks any positional consumer — grep-verified none exists in-repo, but an out-of-repo script reading judge reports by column index would misread; (2) eval log line format changed (pins appended), so log greps expecting the old line ending need updating. A wrong-but-stable sha would make cross-run pin comparisons silently wrong; mitigated by the derivation tests.

## How to revert

git revert c085d89 on factory/task-54 (single self-contained commit: both scripts, the new test, two docs, one pr-assets SVG). No config flip or feature flag exists.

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

