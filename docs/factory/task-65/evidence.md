<!-- factory task 65 · plan-hash e3dfb397218b896566111b309d21edb74f2a9bc2868eaafa1d36961b1175819b -->

# Implementation evidence

## Evidence

Workspace gates (this container carries the runner toolchain; docker absent, so the Makefile's wrapped cargo commands ran directly with identical flags): `cargo test --workspace` → 23 'test result: ok' lines, 591 passed, 0 failed, including the 5 new/updated tests (event::tests::follow_up_proposed_serde_roundtrip, state::tests::follow_up_proposed_is_a_merged_self_loop_only, tests::cmd_followup_creates_the_task_then_dedups, tests::cmd_followups_lists_pending_proposals_only, tests::followup_refusals_write_nothing); `cargo fmt --all --check` → clean (exit 0); `cargo clippy --workspace --all-targets -- -Dwarnings` → no warnings/errors (exit 0). Manual drill through the built binary (/tmp/omp-target/debug/factory, throwaway DB + fixture registry): `followups` on empty store → 'no pending follow-up proposals'; seeded merged+regressed row → full proposal block with drafted prompt; `followup 1 --config …` → 'task 1: follow-up proposed as task 2 (followrepo) — the daemon plans it next tick; it parks for plan approval (factory approve 2)'; store check → task 2 (followrepo, Received) with self-contained prompt, regressed row log carries dedup 'followup:1' → {"type":"follow_up_proposed","followup_task_id":2}, task 1 still Merged; `followups` → empty case again; re-run → 'already proposed as task 2', task count unchanged; `followup 999` → 'factory: task 999: no such task', exit 2. Scope: `git status --short` → exactly the 5 declared files modified + pr-assets/factory-followup/ untracked; `git diff --stat` → 783 insertions, 20 deletions. Commit attempts: eval commit namespace twice → 'git apply write blob: Could not create named temp file in /home/factory/factory/.git/worktrees/task-65/../../objects'; probes: `git hash-object -w` → 'insufficient permission for adding an object to repository database', `mkdir .git/objects/zz-test` → Permission denied, /proc/self/uid_map = '0 100000 65536'. Not caught by these checks: the daemon actually planning the follow-up row end-to-end (worker planning tests pass but no live daemon run), and GitHub-side behavior (none involved — no factory-github changes).

## Risk

Work is uncommitted: a host-side clean/checkout of the worktree before commit would lose it (the Trilium handoff note preserves the description, not the diff). If committed and shipped as-is: worst case is a human proposing a follow-up whose merge regresses again — bounded by the existing plan-approval and owner-gated merge gates; the FollowUpProposed event is additive serde (old logs replay unchanged), Merged stays terminal (no un-close path), dedup followup:<task> bounds proposals at one per regressed task, and the daemon/store/gates are untouched, so the blast radius is one new human verb and one new event type.

## How to revert

No commit exists on the branch (HEAD still f5869e2), so revert = discard the worktree changes: `git checkout -- crates/factory-core/src/event.rs crates/factory-core/src/state.rs crates/factory-cli/src/main.rs docs/specs/12A-orchestration-recovery.md docs/usage-examples.md && rm -r pr-assets/factory-followup/` (run host-side where writable). Once the host commits, revert with a normal `git revert` of the factory(task-65) commit — the change is self-contained (no schema migration, no state written by the daemon).

## Visual evidence

```mermaid
flowchart LR
  W["outcome watcher\n(existing, worker.rs)"] -->|"OutcomeRegression event\n+ packet"| R["regressed row\n(Merged, terminal)"]
  R -->|"factory followups\n(new: list proposals)"| H{{"human"}}
  H -->|"factory followup N\n(new: approval gate)"| C["create_task +\nFollowUpProposed event\n(dedup followup:N)"]
  C -->|"Received row"| D["daemon plan cycle\n(existing)"]
  D --> A["plan approval\n(existing human gate)"]
  A --> M["implement/review/merge\n(existing)"]
  M -->|"watch window"| W
```

