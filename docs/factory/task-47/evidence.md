<!-- factory task 47 · plan-hash d3ea70c23697551533928142877dbee7f0785f1b6b2ff3038b1be51430bb91b9 -->

# Implementation evidence

## Evidence

python3 scripts/test_judge_alignment.py -> 'Ran 37 tests ... OK' (exit 0; covers split determinism, seed matrix incl. byte-stable re-seed, kappa known-value + machine exclusion, metric math incl. zero-denominator n/a + Wilson bounds, ingest validation, pack fields). Seed on committed export: 'seed: 4 machine regression_risk row(s) - 1 FAIL (observed regression), 3 PASS clean, 0 provisional'; labels.jsonl md5 c6588f5d87cbaa3ab15711cddc249b8e identical before and after a second seed run; git status --short empty. Offline report: 'python3 scripts/judge_alignment.py report eval/laya-x.jsonl --split test' -> exit 2, 'error: OpenJev endpoint unreachable at http://192.168.0.126:8088/v1/models' (fail-soft pre-flight is the pinned offline behavior). pack -> exit 0, writes packets/pack-cecfcb252889.md + inbox-cecfcb252889.tsv, prints '10/100 (10%) ... missing 26 of 30 slots'. kappa with zero human rows -> backlog message, exit 0. cargo test --workspace -> 583 passed, 0 failed across 12 crates (factory_store 67 incl. findings_all_with_reclass_roundtrips_the_actor_stamp ... ok; factory-cli 19 incl. cmd_export_writes_one_parseable_line_per_task ... ok which asserts reclassified_by key ships; factory_tui 45 unchanged). Code grep: label_kind "human" written only in seed reclassification extraction and ingest; report/kappa read-only. pr-assets/human-alignment/alignment-loop.svg parses as valid XML. Would NOT catch: live-endpoint judge behavior (2-criteria choice acceptance, digest framing) — unreachable from this environment, so the HTTP call path is exercised only by its pinned exit-2 pre-flight and the unit-tested metric core; operator-facing docker target not dry-run (no make/docker in this container).

## Risk

Additive surface only: new store method, one new JSON key in export rows, new scripts + eval/alignment inputs, Makefile target. Worst case if shipped: a math bug in seed/report produces misleading alignment metrics — metrics are informational and never gating (documented in README/usage-examples), and every report pins sha256 + rubric version so a bad reading is attributable; no runtime path of the daemon, judge instrument (judge_openjev.py untouched), or TUI changes behavior. Export rows gain a key — consumers parse by key, additive-safe.

## How to revert

Revert the two branch commits on factory/task-47: git revert 39cb4fc 5caa59b (or drop the PR merge commit); the change is self-contained in those commits — no config flip, no feature flag needed.

## Visual evidence

```mermaid
graph LR
  E[factory export laya] --> P[judge_alignment.py pack]
  P --> H[human labels PASS/FAIL per mode]
  H --> I[ingest -> labels.jsonl human rows]
  E --> S[seed -> machine rows + FP rows]
  I --> K[kappa Cohen's kappa]
  S --> K
  I --> R[report live judge binary questions test split]
  S --> R
  R --> G[TPR/TNR/precision/recall per question]
```

![Committed alignment-loop diagram (same loop, rendered SVG)](https://github.com/Ajohnson-1/factory/raw/factory/task-47/docs/factory/task-47/images/alignment-loop.svg)

