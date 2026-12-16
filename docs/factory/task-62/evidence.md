<!-- factory task 62 · plan-hash f1e0a23b23e13d5aa1ce2e152bddee89b6bc8a08d1462e0fb0d0bd7da18b9bcc -->

# Implementation evidence

## Evidence

Tests: `python3 scripts/test_judge_openjev.py` -> 'Ran 20 tests in 0.013s / OK', exit 0, offline (test stubs judge.http_get_json/http_post_json/resolve_api_key; runs in 13ms, no endpoint contact). CLI: `python3 scripts/judge_openjev.py --help` -> exit 0, shows '--confidence-threshold FLOAT ... (default 0.5; report routing for human review only, never gating)'. Validation: `--confidence-threshold 1.5`, `=-0.1`, `abc` -> 'error: argument --confidence-threshold: ...' exit 2 each. Reachability gate (real, loopback): `--base-url http://127.0.0.1:9/v1` -> 'error: OpenJev endpoint unreachable at http://127.0.0.1:9/v1/models: <urlopen error [Errno 111] Connection refused>', exit 2. Import stability: `cd scripts && python3 -c 'import run_eval, judge_openjev; ...'` -> 'run_eval imports OK; resolve_api_key callable: True'. Report shape: throwaway stubbed 2-record fixture run through real main() -> exit 0; stderr 'judge: 2 task(s) -> ... (1 flagged low-conf, tau=0.5)'; report file showed TSV with min_conf/flagged (0.09/yes, 0.94/no), blank line, then the 6-line '# ' section: header '(min_conf < 0.5)', routing note, column row, flagged row '1\tdiscordmod\tReceived\tgood\t0.09\t...\tregressed', 'flag summary: 1/2 records flagged (tau=0.5); flagged outcome labels: 1 regressed, 0 clean, 0 unlabeled', 'flag precision (regressed / (regressed + clean) among flagged): 1'; `grep -v '^#'` recovered strict TSV (header + 2 rows); stdout contained no '#' lines. An accidental malformed-reply in the same demo incidentally proved fail-soft: blank scores, flagged='?', exit 0. Structural: imports are stdlib-only (grep for subprocess/requests/factory/daemon/store -> only 'store_true' false positive); SVG parses as well-formed XML (44 nodes); staged images copy verified byte-identical to committed pr-assets SVG and its blob (32998eef) exists in the object store. Branch: `git log f5869e2..HEAD` -> single commit 48e6512; `git status --short` -> only 'A docs/factory/task-62/images/spot-check-routing.svg'. Would-not-catch: no live-endpoint run (task-container egress allowlist blocks the LAN model server 192.168.0.126:8088 — operator-side `make judge` remains the live check; gate behavior itself proven above); tests stub the systemone contract, so real-model drift (e.g. endpoint stops emitting confidence) would surface only as '?' flags, not an error; whether the drive step commits the staged images copy is outside this sandbox's visibility.

## Risk

Nothing ships to any factory runtime: the change is confined to the operator-side judge script's report output (two new TSV columns + an appended '#'-comment section) and its offline test file — informational, never gating, no factory CLI/store/daemon call added, exit codes and reachability gate unchanged and test-pinned. Worst case if merged: an external consumer parsing judge-report TSV positionally past column 8 breaks (none in-repo; plan assumption 4; reports are gitignored runtime artifacts and external operators re-derive columns by header). Flag semantics are conservative by design: missing confidence flags '?' rather than silently passing.

## How to revert

`git revert 48e6512` on factory/task-62 (single self-contained commit; no config flags, feature flags, or runtime state involved). The staged docs/factory/task-62/images copy is dropped by the same revert (or simply unstaged and deleted).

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

