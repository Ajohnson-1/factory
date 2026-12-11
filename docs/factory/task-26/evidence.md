<!-- factory task 26 · plan-hash 2f99084f31d80763b5ec9fb229429a4b4118b9ec607e10b8451326b939deb422 -->

# Implementation evidence

## Evidence

git rev-list --left-right --count origin/master...HEAD -> '0 4' (0 behind / 4 ahead; pre-merge-guard shape); commits 55a5bb0 (delta), fabeaa5 (pr-assets visual), 468d894 (fmt), bf8cf79 (verdict image). git diff origin/master..HEAD --stat -> review.rs +19/-28, md.rs +1/-4, two SVGs +43 each; no other files. cargo fmt --all -- --check -> exit 0 (before the md.rs reformat the check reported exactly one 'Diff in': md.rs:275, grep count 1 — pre-existing on master, not from this diff). cargo clippy --workspace --all-targets -- -D warnings -> exit 0 (1m13s, dev profile). cargo test --workspace --all-targets -> exit 0: 11 test binaries, every 'test result: ok', zero lines not matching '0 failed', 535 tests passed total (awk sum over the log). Narrow: cargo test -p factory-orchestrator stale_head -> 2 passed 0 failed (stale_head_at_merge_defers_the_closeout, factory_repo_with_a_stale_head_defers_without_parking); targeted run of the seven named tests (race, matching_head_at_merge_closes_the_row_exactly_as_today, no_recorded_head_at_merge_defers_too, factory mismatch, guard_park_resume_closeout_through_the_store, a_merged_pr_closes_the_row_from_every_state_with_a_pr, merged_closeout_records_the_real_pr_number_in_the_row, pr_closed_park_resume_repark_abandon_through_the_store) -> 7 passed 0 failed. Static: observe_merge signature unchanged (review.rs:406-410), worker call sites worker.rs:1851/1859/1869 unchanged (grep); no gate_clean/tri_clean references remain (grep exit 1). Would-not-catch: tests drive apply_merge_observation over a scripted PrState — real GitHub behavior of pr_for_branch/map_pr_entry (head lag, squash-merge state) is not exercised; fmt/clippy verdicts are toolchain-dependent (host rustfmt 1.11/cargo 1.100; the container image's gate path is unverifiable here — no docker — and an older container rustfmt could format the md.rs hunk the other way); the 15s per-tick warning cadence and the human takeover/resume flow the warning names are not test-covered.

## Risk

Worst case: the gate defers a legitimate closeout when the recorded head and GitHub's reported head diverge (e.g. a sibling push between the daemon's record and the merge) — the row stays AwaitingMerge with a loud warning every 15s tick until a human takes over/resumes/cancels; fail-closed direction: no events, no Merged, no guard park, no token revoke, no state change. The cleanup delta is test-only (no production runtime path touched); the md.rs hunk is formatting-only. If the canonical container gate pins an older rustfmt than the host's 1.11, the single md.rs hunk is the one conflict surface.

## How to revert

git revert bf8cf79 468d894 fabeaa5 55a5bb0 on factory/task-26, or reset the branch to origin/master 551bdf7 — the branch delta is purely additive on top of master; the stale-head gate itself already lives in master via PR #21 and is untouched by any of these commits. Pre-rebase states preserved at backup/task-26-prerebase (57f55ee) and backup/task-26-rebase-v1 (397a950).

## Visual evidence

```mermaid
graph TD
    A["observe_merge(cfg, deps, out) — IO shell; signature and the worker's three call sites unchanged"] --> B{"gh.pr_for_branch"}
    B -->|None| W["Waiting"]
    B -->|"Some(pr)"| C["apply_merge_observation — private decision half"]
    C --> D{"pr.merged?"}
    D -->|no| E{"pr.closed?"}
    E -->|yes| F["observe_pr_closed — park (master 601655e, unchanged)"]
    E -->|no| G["open-PR head reconcile — adopt PrUpdated (unchanged)"]
    D -->|yes| H["sha = merge_sha or head_sha"]
    H --> K{"STALE-HEAD GATE: store.latest_head == pr.head_sha ?"}
    K -->|"mismatch, or none recorded"| L["loud warning: task, PR #, merged head, recorded head — then Waiting; row stays AwaitingMerge; no events, no Merged, no park, no revoke; repeats every 15s tick until a human acts"]
    K -->|match| M["factory merge guard (unchanged)"]
    M --> N["merged_closeout + token revoke — 'PR merged at SHA — task closed'"]
```

![BEFORE: the task-17 race as it happened (77aed57 pushed, PR #37 merged at pre-fix b6bca65, stale merge certified, fix recovered by hand as 86df14d). AFTER: the merged-branch gate. Same diagram committed at pr-assets/stale-head-gate/stale-head-gate.svg for the §9 gist embed.](https://github.com/Ajohnson-1/factory/raw/factory/task-26/docs/factory/task-26/images/stale-head-gate.svg)

