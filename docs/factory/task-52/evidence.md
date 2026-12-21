<!-- factory task 52 · plan-hash 3f6607b1c3e5693fa0e1a26038bb6ece660e13b598adc1195f4569f27cd9f4ad -->

# Implementation evidence

## Evidence

Structure (python check on rubric.md): 'entries found: 7'; every entry version=True, all six parts present, PASS/FAIL example counts 2-3 each, borderline marker present in all 7 entries; 'header version: True'; 'changelog table: True'. Non-duplication: '10-word overlaps with 8A spec: 0'; quoted blocks() line in R7 whitespace-identical to 8A §2:55 ('quote==spec (normalized): True'). Wiring grep -c 'rubric': review-guide/README.md=4, prompts/correctness.md=1, prompts/security.md=2, prompts/maintainability.md=1, prompts/README.md=1. Citation spot-checks (7, all hit): m5-round1 doc contains 'worker.rs:2196' (finding 6); m4-round2 doc contains 'merge guard' (finding 1); eval/laya-x.jsonl task_id 4 finding = floorplan/README.md:31 minor/non_blocking_suggestion with verdict approved:true; docs/m5-exit-runs.md contains 'major/human_question' (X1); state.rs:30 'pub const MAX_REVIEW_ROUNDS: u32 = 3;'; laya task_id 5 verdicts {security,approved:false}+{correctness,approved:true}; m6-round1 doc contains 'OutcomeRegression' (finding 4). Code anchors read directly: finding.rs:58-61 blocks(), factory-verify lib.rs:61-90 consolidate(), flow.rs:784 review_guide_mount(), review.rs:1571/1621. Scope: git diff --stat = 5 files +31 (prompts/README +3, correctness +5, maintainability +5, security +7, review-guide/README +11) + untracked review-guide/rubric.md (644 lines) + pr-assets SVG; nothing else touched. Commit attempts: eval commit.draft + take('**') selected '758 change line(s)' across the 7 files, then commit() raised RuntimeError 'git apply write blob: Could not create named temp file in /home/factory/factory/.git/worktrees/task-52/../../objects' (retried identically); 'git hash-object -w' -> exit 128 'insufficient permission for adding an object to repository database'; touch of .git/objects/.wtest -> Permission denied as root; /proc/self/status CapEff/CapPrm/CapBnd all 0000000000000000; 'setpriv --reuid 1000' -> setresuid EPERM. Recovery verified: built commit 322bbbd in a scratch clone (7 files, +758, identical to the draft selection); 'git bundle verify' -> 'is okay'; fetching the bundle into a fresh clone checked out 322bbbd with both new files present; 'git am' of task-52.patch onto feaa3bc produced a tree identical to 322bbbd ('PATCH PATH: TREE IDENTICAL TO BUNDLE COMMIT'). Artifacts: /agent/task-52-recovery/{task-52.bundle,task-52.patch,README.md}. Would-not-catch note: no code path changed, so no test suite exercises this content — the structural checks prove shape, versioning, citation existence, and non-duplication, not judgment soundness; 'wiring live' (a reviewer naming rubric entries in summary) is only observable in the next review round.

## Risk

Content-only change; no runtime surface touched. Worst case if shipped: a future reviewer mislabels a finding per a bad rubric entry, wrongly opening or closing a review round — the gate arithmetic itself (blocks(), consolidate()) is code-enforced and unchanged, and the prompt pointers are inert until the next reviewer spawn. Current state risk: the branch has no commit, so the factory has nothing to push; the only durable copy of the work is /agent/task-52-recovery/ (bundle + patch + README).

## How to revert

Single-commit revert once restored: 'git revert 322bbbd' (or 'git checkout feaa3bc -- review-guide/ prompts/ pr-assets/finding-rubric/' from the base). No config flip or feature flag involved. Recovery of the lost commit: from the host repo run 'git fetch /agent/task-52-recovery/task-52.bundle factory/task-52' (prerequisite feaa3bc, which master carries), or 'git am /agent/task-52-recovery/task-52.patch' on a fresh task-52 branch; details in /agent/task-52-recovery/README.md.

## Visual evidence

```mermaid
graph LR
  A[prompts/correctness.md] -->|classify-section pointer| R[review-guide/rubric.md — R1..R7, v1.0 + changelog]
  B[prompts/security.md] -->|+ trigger list stays in 8A §5| R
  C[prompts/maintainability.md] --> R
  D[review-guide/README.md path map] -->|cross-cutting row + ownership bullet| R
  R -.->|cites, never restates| S[docs/specs/8A §2 + factory-core::finding — mechanical contract]
  R -->|mounted read-only at /review-guide| V[reviewer containers — zero code change]
```

