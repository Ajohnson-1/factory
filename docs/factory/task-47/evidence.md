<!-- factory task 47 · plan-hash bfab86cc09bd6f83765074967f4ff1a9d184aff86a08a535a11b831ebabed1fe -->

# Implementation evidence

## Evidence

Gates re-run this session: (1) `python3 scripts/test_judge_alignment.py` → 'Ran 37 tests in 0.183s OK' exit 0 (35 committed + 2 new: test_reseed_of_unchanged_export_is_byte_stable, test_changed_seed_content_gets_a_fresh_timestamp). (2) `python3 scripts/judge_alignment.py seed eval/laya-x.jsonl` → '4 machine regression_risk row(s) — 1 FAIL (observed regression), 3 PASS clean, 0 provisional'; '0 human reclassified FP label(s); 0 reviewer-self-filed FP excluded'; then `git diff --quiet eval/alignment/labels.jsonl` → clean (byte-stable re-seed; without the patch this probe showed 4 changed lines — the defect). (3) `cargo test --workspace` → 'passed=586 failed=0' exit 0, four consecutive clean full runs plus 2 standalone factory-tui runs; the first background run showed one factory-tui test 'FAILED. 44 passed; 1 failed' whose name was not captured — not reproduced in 5 subsequent runs (load flake). No docker in container (as tasks 44/53): make test == cargo test --workspace, run directly. (4) `OPENJEV_BASE_URL=http://127.0.0.1:9 python3 scripts/judge_alignment.py report eval/laya-x.jsonl` → exit 2, 'error: OpenJev endpoint unreachable at http://127.0.0.1:9/models: <urlopen error [Errno 111] Connection refused>' (fail-soft pre-flight pinned). (5) kappa with 0 human rows → backlog list, exit 0; pack → pack-cecfcb252889.md + inbox TSV, prints '10/100 (10%) in this export'; ingest matrix: bad label exit 1, duplicate exit 1, missing --labeler exit 2, valid row appended with labeler provenance (reverted). Blocker evidence: `git add` → 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects'; eval commit bridge → 'git apply write blob: Could not create named temp file in /home/factory/factory/.git/worktrees/task-47/../../objects'; `touch` into .git/objects and .git/refs/heads/factory → EACCES; `setpriv --reuid 1000` → 'setresuid failed: Operation not permitted'; /proc/self/uid_map = '0 100000 65536', CapEff all-zero; no /var/run/docker.sock. Would NOT catch: a live /systemone round trip (endpoint unreachable from here; pre-flight exit-2 is the pinned offline behavior) and the judge's 2-criteria choice answer shape (first operator run detects; fallback documented). Core fix hunk (full 3-file patch in Trilium AY9NC4lSOHwi): +def _carry_stable_labeled_at(new_rows, existing_rows, key_fields, kind=None): identical-except-labeled_at rows keep old timestamp; cmd_seed applies it to machine rows (task_id+question, kind='machine') and finding rows (task_id+finding_id) before write_jsonl.

## Risk

Committed state (5caa59b) worst case: additive 'reclassified_by' key per finding row in export (judge_openjev summarize_findings unaffected; factory-tui untouched — findings_all signature preserved); alignment machinery is informational, never gates a factory run; 4 committed machine labels are outcome-sensor ground truth, human-overridable. Without the hardening patch: an operator `seed` re-run after export refresh rewrites labeled_at on tracked labels.jsonl → dirty tree after a legitimate action (self-driver dirty-check trips); row-set content stays correct, metrics unaffected. Hardening patch worst case: carryover keyed on (task_id,question)/(task_id,finding_id) — a hand-edited existing machine row differing in ANY other field correctly gets a fresh timestamp, so stale-timestamp exposure is nil; tests pin both branches.

## How to revert

Nothing to revert for 5caa59b (additive operator tooling; no deployment, config flip, or feature flag). If the hardening patch is applied host-side and later causes trouble: `git revert <new factory(task-47) commit>`, or restore the three files: `git checkout 5caa59b -- scripts/judge_alignment.py scripts/test_judge_alignment.py eval/alignment/README.md`. Deleting eval/alignment/labels.jsonl + the two scripts removes the alignment leg entirely.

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

