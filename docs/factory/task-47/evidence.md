<!-- factory task 47 · plan-hash 2715fe62321499f1d904b05239950b0674dcaeba0893471df17619f4b88b83d2 -->

# Implementation evidence

## Evidence

Python: 'python3 scripts/test_judge_alignment.py' -> 'Ran 35 tests ... OK' (split salt stability + pinned task assignments, seed matrix on synthetic exports, kappa known-value closed forms kappa=0.5/po=0.75/pe=0.5 + degenerate cases, machine-row exclusion, metric math tpr=3/7 tnr=2/3 precision=3/4 f1=6/11, zero-denominator n/a, Wilson [0.2366,0.7634] for 5/10 and [0,0.2775] for 0/10, ingest bad-label/dup/blank/header errors, pack evidence fields, argv normalization, report pre-flight exit 2). Rust: 'cargo test --workspace' -> 23 suites 'test result: ok', 583 passed 0 failed (incl. new findings_all_with_reclass_roundtrips_the_actor_stamp: Some('stirmmy')/None round-trip, and extended cmd_export_writes_one_parseable_line_per_task asserting reclassified_by ships); 'cargo fmt --all -- --check' clean; 'cargo clippy --workspace --all-targets -- -Dwarnings' clean. NOTE: cargo ran directly — docker/make are absent from this container, so 'make test'/'make alignment' could not be executed here; the alignment target is a verbatim mirror of the judge target (same $(if $(ARGS),...) idiom, tab indentation verified). Seeds: 'python3 scripts/judge_alignment.py seed eval/laya-x.jsonl' -> '4 machine regression_risk row(s) — 1 FAIL (observed regression), 3 PASS clean, 0 provisional'; labels.jsonl has exactly 4 unique rows (task 7 FAIL provenance observed_sha 443a2b737d0c7a9dc87b4e215d8b9b859ee7e7db, merged_at 2026-12-01T20:12:52.710375605Z, watch_days 7, window_elapsed true; tasks 1/3/9 PASS); re-run seed -> still 4 rows (idempotent); human-row smoke: ingest appends label_kind=human rows, seed preserves them, human FAIL overrides machine PASS in effective view, duplicate refused exit 1, --force appends. Pack: worksheet + inbox written (10 tasks x 3 questions, label blank), progress '10/100 (10%) ... missing 26 of 30 slots'. Kappa empty-subset -> backlog list, exit 0. Findings: correctness 4 / security 3, fp-rate 0.0000, recall side named (G3/G11). Report: exit 2 at http://127.0.0.1:9/v1 ('Connection refused') AND at the live endpoint http://192.168.0.126:8088/v1 ('HTTP Error 401: Unauthorized' — reachable but no OPENJEV_API_KEY in this environment; the fail-soft ladder is the pinned offline-verifiable behavior). git check-ignore confirms packets/ + alignment-*.tsv ignored while labels.jsonl/RUBRIC.md/README.md stay trackable. Commit blocker proofs: 'git hash-object -w' -> 'insufficient permission for adding an object to repository database'; 'git update-ref refs/tmp-probe HEAD' -> 'Unable to create ...lock: Read-only file system'; commit bridge -> RuntimeError 'git apply write blob: Could not create named temp file'; diagnostics: /proc/self/uid_map '0 100000 65536', CapEff 0, objects dirs 1000:996 755 (258/258), /home/factory/factory ro-mounted. Would-not-catch: a live /systemone round trip (no credentials here — first operator run probes the 2-criteria choice answer shape; noul>=0.5 fallback documented), the Makefile target at runtime (no docker/make in this container), and reviewer recall (deferred to N-1 replay by design).

## Risk

If committed and shipped as-is: the export gains one additive key (reclassified_by) per finding row — judge_openjev's summarize_findings reads the nested finding object and is unaffected; factory-tui untouched (findings_all signature preserved); alignment machinery is informational and never gates a factory run; the 4 committed machine labels are outcome-sensor ground truth, human-overridable. Worst case: a rubric cut is later judged wrong — mitigated by the versioned-rubric gating rule (re-score against the same labels before merge) and the report header pins.

## How to revert

Single-commit revert on the factory branch once committed host-side (git revert <sha>), or reset factory/task-47 to feaa3bc (base). No deployment, config flip, or feature flag is involved — the changes are operator-side tooling (scripts/, eval/alignment/, Makefile target) plus one additive export field; deleting eval/alignment/labels.jsonl and the two scripts removes the alignment leg entirely.

## Visual evidence

```mermaid
flowchart LR
  E[factory export laya<br/>operator refresh] --> S[seed<br/>machine ground truth<br/>12A outcome sensor]
  E --> P[pack<br/>worksheet + inbox TSV]
  S --> L[(labels.jsonl<br/>4 machine rows:<br/>t7 FAIL w/ observed_sha<br/>t1/3/9 PASS)]
  P --> H[HUMAN labels<br/>quality/plan_accuracy 100% human]
  H --> I[ingest --labeler<br/>append-only human rows]
  I --> L
  L --> K[kappa<br/>Cohen's k, human rows only<br/>>0.6 acceptable, >0.8 strong]
  L --> R[report --split test<br/>live judge, binary PASS/FAIL<br/>TPR/TNR/precision/recall/F1<br/>Wilson 95% + pins + exit-2 pre-flight]
  R --> G[gate evidence per question<br/>caveat: digest leaks labels until G1]
```

![Alignment loop + first-tranche state (committed under docs/factory/task-47/images/ and pr-assets/human-alignment/; renders in the PR once the worktree is committed host-side)](https://github.com/Ajohnson-1/factory/raw/factory/task-47/docs/factory/task-47/images/alignment-loop.svg)

