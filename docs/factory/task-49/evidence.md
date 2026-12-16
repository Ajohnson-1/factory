<!-- factory task 49 · plan-hash 123de96559b4927681d7165bf5802d94a9960f283667ecb2afcb85f91e000b33 -->

# Implementation evidence

## Evidence

(1) python3 scripts/test_replay_reviewers.py → 'Ran 70 tests in 0.471s / OK', exit 0, zero network (injected chat transport; harvest via throwaway git repo). (2) Seed integrity script: 4 cases, unique ids, all curated:true, all head_sha pass 'git cat-file -e <sha>^{commit}', both capability expected files present at head via 'git show <head>:<file>' exit 0. (3) python3 scripts/replay_reviewers.py --role security → exit 2 'no prompt change to score: prompts/security.md is identical to prompts/security.md @ master (blob 3c7710c…)'; --role planner/--role implementer → exit 2 'replay is reviewer-roles-only (correctness/security/maintainability)'; --role auto → exit 2 'no reviewer prompt differs from master'; --role security --old-prompt <modified> --base-url http://127.0.0.1:9/v1 → exit 2 'model endpoint unreachable at …/models: Connection refused' before any case call. Real endpoint 192.168.0.126:8088/v1/models returns HTTP 401 (no key in env) → live KEEP/REJECT not observable here; gate arithmetic unit-proven (test suite gate-matrix: floor breach→1, capability regression with equal aggregate→1, keep→0, exit-2 paths). (4) harvest --export eval/laya-x.jsonl --dry → exit 0, '0 candidate(s), 4 skip note(s)', SKIPs name tasks 1/3 known-good and 5/9 (security) capability, 'DRY — zero writes'; no replay-report files created. (5) cargo fmt --all --check exit 0; cargo clippy --workspace --all-targets -- -Dwarnings exit 0; cargo test --workspace exit 0 (102+66+45+19 passed, 0 failed). (6) git check-ignore -v eval/replay-report-test.tsv → .gitignore:23 match. (7) Commit attempt: 'git add' → 'error: insufficient permission for adding an object to repository database /home/factory/factory/.git/objects'; harness commit tool → 'git apply write blob: Could not create named temp file in …/objects'; uid_map '0 100000 65536'; reflog worktrees/task-48/logs/HEAD shows 'commit: factory(task-48): impl — …' by Andrew Johnson (host daemon) — the established commit path. Would-not-catch: unit tests don't exercise the real omlx endpoint's verdict formatting (401 here); they also don't validate the Rust↔Python verdict-schema drift until a prompt/schema change desyncs (drift surfaces as FAIL, by design); Makefile targets were not executed (no make/docker in env) — only textually matched against the judge/eval recipe pattern.

## Risk

Additive-only change (5 new files, 4 doc/config edits); no Rust, CI, or pipeline-behavior change — the scorer is an operator-run pre-merge gate, never automatic. Worst case if shipped: a noisy/weak endpoint yields a misleading gate verdict an operator trusts for one prompt change; bounded by the capability non-regression hard rule, the instrument-pinned report, and the fact that merging still requires the normal PR path. Case-file/dataset errors (bad diff, wrong expected) surface as FAIL/exit-2 on the affected role only.

## How to revert

Single factory(task-49) commit on branch factory/task-49: 'git revert <sha>' or delete the 9 paths (scripts/replay_reviewers.py, scripts/test_replay_reviewers.py, eval/replay-cases.jsonl, pr-assets/replay-scorer/, docs/factory/task-49/, plus the .gitignore/Makefile/prompts/README.md/docs/usage-examples.md edits). No config flip or feature flag exists — none is needed, nothing is wired into CI.

## Visual evidence

```mermaid
flowchart LR
  H[laya export + checkouts] -->|harvest: freeze diffs| C[eval/replay-cases.jsonl committed curated]
  P[prompts/<role>.md new vs --old-ref] --> S[scripts/replay_reviewers.py score]
  C --> S
  S -->|chat/completions temp 0| M[omlx /v1 Qwen4-35B-A3B-8bit]
  M --> S
  S --> G{KEEP iff new_overall >= floor AND capability passes not down}
  G -->|exit 0| K[gate: KEEP]
  G -->|exit 1| R[gate: REJECT]
  G -->|exit 2| I[infra: identical prompts / non-reviewer role / no cases / endpoint down]
  S --> T[eval/replay-report-stamp.tsv gitignored: model + prompt blob SHAs + case hash + verdict]
```

![Committed visual: the replay scorer flow and gate semantics (also at pr-assets/replay-scorer/replay-gate.svg per AGENT.MD §9)](https://github.com/Ajohnson-1/factory/raw/factory/task-49/docs/factory/task-49/images/replay-gate.svg)

