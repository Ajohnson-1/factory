<!-- factory task 49 · plan-hash 26cbe9ee2be5f30eef8939366eba20ecf82031d7f0c7f34394f0ad52f6b911ce -->

# Implementation evidence

## Evidence

python3 scripts/test_replay_reviewers.py → 'Ran 70 tests in 0.460s / OK', exit 0 (FakeChat-injected model calls; fake.invalid reserved-TLD URLs only — zero network). Seed integrity script over eval/replay-cases.jsonl → 'capability: 2 known-good: 2 / SEED INTEGRITY: OK': all 4 head_shas pass git cat-file -e <sha>^{commit}; each capability diff contains its expected file and git show <head> -- <file> has non-empty +/- lines; curator_notes cite in-tree sources. Live exit-2 checks: '--role security' unchanged prompts → exit 2 'no prompt change to score: prompts/security.md is identical to prompts/security.md @ master (blob 3c7710c0…)'; touched prompt + --base-url http://127.0.0.1:9/v1 → exit 2 'model endpoint unreachable at http://127.0.0.1:9/v1/models: Connection refused' (probe precedes case loop; unit test test_unreachable_endpoint_exit_2_before_any_case_call pins it); --role planner/implementer/qa → exit 2 reviewer-only; --role auto README-only → exit 2; --role auto with planner.md touched → exit 2 'non-reviewer role(s): planner' (temp edits restored, tree clean). 'harvest --export eval/laya-x.jsonl --dry' → exit 0, zero writes, loud SKIPs (checkout /home/factory/DiscordMod absent), candidates = tasks 5+9 security capability + 1+3 known-good as the plan predicted. cargo fmt --all --check → exit 0. CARGO_TARGET_DIR=/tmp/task49-gate cargo clippy --workspace --all-targets -- -Dwarnings → exit 0; same-dir cargo test --workspace → all binaries ok, 582 passed / 0 failed, exit 0. Would-not-catch notes: no docker here, so the make recipes themselves (docker wrappers) were not executed — only their underlying commands; no live KEEP/REJECT was possible (192.168.0.126:8088 timed out), so real-model verdict quality is unproven — only the gate arithmetic and plumbing; the first shared-target-dir cargo test run failed one factory-core test from a stale concurrent-build artifact ('user-testing' reviewer, in neither this tree nor master) — the private-dir green run is the authoritative gate result.

## Risk

Blast radius is bounded: the scorer is operator-run pre-merge tooling, wired into no CI job and no daemon path. Worst cases: (a) a bad prompt change passes the gate — bounded by a small curated case set and single temperature-0 runs, which is exactly why the gate is advisory-plus-report and spot_audit_pass remains the high-fidelity path; (b) the Python verdict-parse mirror drifts from the Rust contract — drift surfaces as loud FAIL (exit 1), never a silent KEEP; (c) harvest writes to the case file — it refuses to rewrite a file containing malformed rows, never clobbers curated:true rows, and writes atomically via .tmp+os.replace. No runtime, store, or pipeline behavior is touched.

## How to revert

git revert 6e5b91f on factory/task-49 (the single impl commit; the follow-up commits cdbcb10/3dfd741 only touch factory-owned docs/factory/task-49/ records). No feature flag or config flip exists — the instrument is inert unless an operator runs make replay. Alternatively the factory can drop/reset the branch to feaa3bc before merge.

## Visual evidence

```mermaid
flowchart LR
  A[prompts/<role>.md change] --> B[scripts/replay_reviewers.py]
  B --> C{role resolution}
  C -->|non-reviewer / none / multi| X[exit 2]
  C -->|exactly one reviewer role| D[old vs new prompt pair]
  D -->|identical blobs| X
  E[eval/replay-cases.jsonl curated] --> F[replay: capability + known-good]
  D --> F
  F -->|chat/completions temp 0| G[omlx reviewer-class endpoint]
  G -->|unreachable| X
  F --> H{gate}
  H -->|new overall < floor OR capability passes dropped| R[exit 1 REJECT + TSV report]
  H -->|new >= floor AND capability holds| K[exit 0 KEEP + TSV report]
```

![Committed replay-gate diagram (same asset under pr-assets/replay-scorer/ per the visual rule)](https://github.com/Ajohnson-1/factory/raw/factory/task-49/docs/factory/task-49/images/replay-gate.svg)

