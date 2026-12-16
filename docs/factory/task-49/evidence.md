<!-- factory task 49 · plan-hash 26cbe9ee2be5f30eef8939366eba20ecf82031d7f0c7f34394f0ad52f6b911ce -->

# Implementation evidence

## Evidence

python3 scripts/test_replay_reviewers.py → 'Ran 70 tests in 0.465s / OK', exit 0 (no network: injected chat + throwaway-git harvest tests). Seed integrity: 4/4 head_sha pass git cat-file -e; capability diffs contain expected files (git show 61259e6 -- .github/workflows/recheck.yml and 07fbf68 -- crates/factory-exec/src/egress.rs non-empty; filename present in case diff). Live exit-2 paths observed: --role security unchanged → 'no prompt change to score ... identical ... @ master (blob 3c7710c)' exit 2; --role planner/implementer → 'reviewer-roles-only' exit 2; --role auto + temp planner.md edit → 'changed prompts include non-reviewer role(s): planner' exit 2 (tree restored, git status clean); --base-url http://127.0.0.1:9/v1 → 'Connection refused' exit 2; real endpoint http://192.168.0.126:8088 → 'HTTP Error 401: Unauthorized' exit 2 before any case call, zero writes. Harvest: harvest --export eval/laya-x.jsonl --dry → exit 0, SKIP notes for tasks 1/3/5/9 (predicted capability/known-good tasks), git status byte-identical before/after. Gates: cargo fmt --all --check OK; cargo clippy --workspace --all-targets -- -Dwarnings exit 0; cargo test --workspace exit 0, 582 passed 0 failed (initial single failure = stale /tmp/omp-target artifact with user-testing expectation from a removed worktree, confirmed via strings + repo-wide grep absence; touch+recompile → green). git check-ignore -v eval/replay-report-2026-12-16.tsv → '.gitignore:23:eval/replay-report-*.tsv'. Would not catch: no live model response was scored (verdict-shape drift and actual replay behavior on the omlx endpoint remain unexercised end-to-end).

## Risk

Operator-facing tool only — not wired into CI, so it cannot block, alter, or mislead the running pipeline; the only runtime surface is two additive Makefile targets. Worst case: a misleading KEEP/REJECT score influences a human prompt-keeping decision, or a wrong verdict-contract mirror scores a valid verdict FAIL — both bounded by the report pinning instrument state (model, prompt blob SHAs, case hash) and by the gate being a pre-merge human act.

## How to revert

git revert 6e5b91f — single commit on factory/task-49 touching only scripts/, Makefile, eval/replay-cases.jsonl, .gitignore, prompts/README.md, docs/, pr-assets/; no Rust or runtime behavior, so revert is side-effect-free.

## Visual evidence

```mermaid
graph TD; H[laya export + registry checkouts] -->|harvest: freeze diffs, dedupe by id, curated never clobbered| C[eval/replay-cases.jsonl
committed, curated sign-off]; P[prompts/<role>.md
old vs new-ref] --> S[scripts/replay_reviewers.py score]; C --> S; S -->|chat/completions temp 0, system=role prompt user=constraint block| M[omlx /v1 Qwen4-35B-A3B-8bit]; M --> S; S --> G{gate: new_overall >= min_score
AND capability passes not down}; G -->|exit 0| K[KEEP the prompt change]; G -->|exit 1| R[REJECT + eval/replay-report-stamp.tsv gitignored]; G -->|exit 2 infra| R
```

![Committed gate diagram (same flow) under pr-assets/replay-scorer/replay-gate.svg as well.](https://github.com/Ajohnson-1/factory/raw/factory/task-49/docs/factory/task-49/images/replay-gate.svg)

