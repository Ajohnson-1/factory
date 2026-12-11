<!-- factory task 26 · plan-hash 842cfb83f43406c59d8e0a06653d2516a14a748c0aabbb1c7a30ef51e33b9550 -->

# Implementation evidence

## Evidence

RED (fresh, this round): backed up review.rs, temporarily replaced the gate comparison at review.rs:487 with .is_some_and(|_| true), ran `cargo test -p factory-orchestrator stale_head` -> exit 101, 'test result: FAILED. 0 passed; 2 failed': stale_head_at_merge_defers_the_closeout panicked at review.rs:2652 'a stale head must defer left: Merged right: Waiting' (closeout certifies the stale merge — the task-17 failure mode) and factory_repo_with_a_stale_head_defers_without_parking panicked at review.rs:2824 'left: Escalated right: Waiting' (guard parks instead of deferring). Restored byte-identical (cmp clean, git status --porcelain empty). GREEN: `cargo test -p factory-orchestrator` -> 95 passed 0 failed (all four gate tests + park/guard/M5 sections). Workspace gates on the final tree: `cargo fmt --all -- --check` -> exit 0; `cargo clippy --workspace --all-targets -- -D warnings` -> exit 0 (no warnings emitted); `cargo test --workspace --all-targets` -> exit 0, 11 'test result: ok' binaries, awk-summed 535 passed / 0 failed, zero error/FAILED/failures lines. Structural: gate at review.rs:484-505 runs before the factory guard (507+) and closeout; worker's three call sites (worker.rs:1851/1859/1869) and the observe_merge signature unchanged; branch diff vs master = review.rs +19/-28 (test-only), md.rs fmt hunk, two SVGs, two docs — no factory-core/factory-github delta. Would-not-catch: the tests drive apply_merge_observation directly over scripted PrState, not the live gh.pr_for_branch poll or the worker drive loop; gates ran on host cargo 1.100/rustfmt 1.11, not the Makefile container path (if the container pins an older rustfmt, the single md.rs hunk is the only formatting-conflict surface — a pre-existing master mismatch, not from this diff).

## Risk

Zero runtime delta this round (verification-only; tree clean). The shipped branch delta: the gate defers a legitimate closeout when the recorded head and GitHub's reported head diverge (e.g. a sibling push between record and merge) — fail-closed: loud warning every 15s tick, row stays AwaitingMerge, no events, no Merged, no guard park, no token revoke, until a human takes over/resumes/cancels. The clean_sqlite consolidation is test-only; the md.rs hunk is formatting-only.

## How to revert

Nothing to revert this round (no new commits). Branch delta reverts via `git reset --hard origin/master` (551bdf7) or reverting 52f7d1a/bf8cf79/468d894/fabeaa5/55a5bb0 on factory/task-26; the gate itself lives in master via PR #21 and is untouched by the branch delta (its revert would be a separate master-level decision).

## Visual evidence

```mermaid
graph TD; A["observe_merge — IO shell; signature + worker call sites unchanged"] --> B{"gh.pr_for_branch"}; B -->|None| W["Waiting"]; B -->|"Some(pr)"| C["apply_merge_observation"]; C --> D{"pr.merged?"}; D -->|no| E{"pr.closed?"}; E -->|yes| F["observe_pr_closed — park (unchanged)"]; E -->|no| G["open-PR head reconcile — PrUpdated (unchanged)"]; D -->|yes| H["sha = merge_sha or head_sha"]; H --> K{"STALE-HEAD GATE: latest_head == pr.head_sha?"}; K -->|"mismatch / none"| L["loud warning, Waiting; row stays AwaitingMerge; no events/Merged/park/revoke; repeats per tick"]; K -->|match| M["factory merge guard (unchanged)"]; M --> N["merged_closeout + revoke — 'PR merged at SHA — task closed'"]
```

![Committed diagram (bf8cf79); identical copy at pr-assets/stale-head-gate/stale-head-gate.svg for the §9 gist embed.](https://github.com/Ajohnson-1/factory/raw/factory/task-26/docs/factory/task-26/images/stale-head-gate.svg)

