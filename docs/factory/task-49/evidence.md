<!-- factory task 49 · plan-hash 26cbe9ee2be5f30eef8939366eba20ecf82031d7f0c7f34394f0ad52f6b911ce -->

# Implementation evidence

## Evidence

1) `python3 scripts/test_replay_reviewers.py` -> 'Ran 70 tests in 0.476s / OK' exit 0, zero network (module-level chat()/probe injected; unreachable-endpoint test hits 127.0.0.1:1). 2) Seed-case integrity script over eval/replay-cases.jsonl -> 'ALL OK': 4 cases (2 capability + 2 known-good), unique ids, all curated:true, all head_sha pass `git cat-file -e`; capability diffs contain expected files — `git show 61259e6 -- .github/workflows/recheck.yml` and `git show 07fbf68 -- crates/factory-exec/src/egress.rs` both non-empty; curator_notes cite only existing sources (plans/m4-review-findings-2026-12-02.md, PR #46, eval/cases.jsonl precedent). 3) `python3 scripts/replay_reviewers.py --role security` with prompts unchanged vs master -> exit 2, 'no prompt change to score: prompts/security.md is identical to prompts/security.md @ master (blob 3c7710c0...)'. 4) Same with prompts/security.md touched + `--base-url http://127.0.0.1:1/v1` -> exit 2 'model endpoint unreachable ... Connection refused', zero case PASS/FAIL lines emitted (probe fails before any call); tree restored after. 5) `--role planner|implementer|qa` -> exit 2 'replay is reviewer-roles-only (correctness/security/maintainability)'; planner.md edit + `--role auto` -> exit 2 'changed prompts include non-reviewer role(s): planner'; both probes reverted, `git status --porcelain --untracked-files=all` = 0 lines. 6) `python3 scripts/replay_reviewers.py harvest --export eval/laya-x.jsonl --dry` -> 4 loud SKIPs for exactly tasks 1,3 (known-good) and 5,9 (capability/security) — checkouts absent in this env — '0 candidate(s), 4 skip note(s)', 'DRY — zero writes', exit 0. 7) `cargo fmt --all --check` exit 0; `cargo clippy --workspace --all-targets -- -Dwarnings` exit 0; `cargo test --workspace` exit 0 -> 582 passed / 0 failed / 0 ignored across 23 test binaries. No docker daemon in this env, so the make targets' wrapped commands (identical flags) were run directly; an initial factory-orchestrator E0004 on `ResultsGate` was a shared CARGO_TARGET_DIR=/tmp/omp-target fingerprint collision with the host repo's build (variant absent from this branch's tree; `git diff feaa3bc..HEAD -- crates/` empty) and vanished on forced factory-core rebuild. Would-not-catch: live model behavior (omlx endpoint never called — gate arithmetic is unit-proven via injected transport; a live KEEP/REJECT run remains unobserved), the make-recipe docker wrapping itself, and Rust<->Python verdict-schema drift (pinned to fixtures of the documented shape; real drift surfaces as FAIL on the first live run).

## Risk

Additive-only change: new script/tests/make targets/case file/docs plus one gitignore line; no Rust, no CI wiring, no runtime pipeline path touched; the gate is a pre-merge operator act that no automation invokes. Worst case if shipped: a broken or misconfigured scorer makes a future operator gate run exit 2 (infrastructure) or print a wrong KEEP that the human then acts on — bounded by the operator in the loop and by the report's pinned instrument metadata.

## How to revert

`git revert 6e5b91f` on factory/task-49 (the only commit carrying code; cdbcb10 touches only factory-owned docs/factory/task-49/*, no overlap). No feature flag, no config flip.

## Visual evidence

```mermaid
graph LR
  C[eval/replay-cases.jsonl
curated: capability + known-good] --> S
  POLD[prompts/<role>.md @ --old-ref] --> S
  PNEW[prompts/<role>.md working tree] --> S
  S[scripts/replay_reviewers.py score
old vs new, temp 0] --> M[omlx /v1 chat/completions]
  M --> S
  S --> G{gate: new_overall >= floor
AND capability passes not down}
  G -->|exit 0| K[gate: KEEP]
  G -->|exit 1| R[gate: REJECT]
  G -->|exit 2| I[infrastructure
identical prompts / unreachable endpoint /
non-reviewer role / zero scoreable cases]
  S --> T[eval/replay-report-<stamp>.tsv
gitignored; pins model + prompt blob SHAs + case hash]
```

![Replay gate flow (committed visual; duplicate of pr-assets/replay-scorer/replay-gate.svg per the approved scope extension)](https://github.com/Ajohnson-1/factory/raw/factory/task-49/docs/factory/task-49/images/replay-gate.svg)

