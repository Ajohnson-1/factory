<!-- factory task 73 · plan-hash a381fb47a0638e9df1186be2276590d984f2efc364d1d1e343a2bbcad7765f12 -->

# Implementation evidence

## Evidence

Sandbox: id=uid0(root), uid_map '0 100000 65536', CapEff/CapPrm/CapBnd=0000000000000000; /work tree + .git/objects + worktree gitdir owned 1000:996 644/755 → edit tool, python open, touch, git hash-object/add/commit all EACCES (no setuid-1000 helper, no docker socket/CLI/make). Gates (in-container, cargo direct — the container IS the runner image, task-57 precedent): cargo test --workspace → 15 suites 'test result: ok', 921 passed / 0 failed total, exit 0 (factory-core 100, factory-orchestrator 162, factory-store 97, factory-discord 60, factory-cli 39, factory-foreman 101, + 9 other suites); cargo clippy --workspace --all-targets -- -Dwarnings → 'Finished dev profile', exit 0, zero warnings; cargo fmt --all --check → clean (FMT_CHECK_OK). All 8 plan criterion greps pass on the tree (task_69_shape_reconciles_to_merged_through_the_human_act, merge_confirm_with_a_stale_head_defers_without_events, factory_repo_never_applies_the_closeout_without_the_human_act, 'the closeout lands for ANY repo' pin unchanged, fn drive_licensed + merged_or_closed_polls_never_license_the_drive, MergeConfirm/cmd_merge_confirm/VERB_MERGE_CONFIRM/merge_confirm_button_records_the_human_act, the four doc greps, test -f pr-assets/merge-confirm/reconcile-flow.svg). Recovery verified: git bundle verify → 'is okay'; fresh clone of /work + fetch bundle + reset → tree 4d6b52400a52b70c6621c572c193126ae2265749; fresh clone + git am of the patch → identical tree; both equal the source commit's tree. SVG parses via xml.etree. git status in the clone: exactly the 14 in-scope files + pr-assets/merge-confirm/, nothing else. Would-not-catch: the live daemon fold-forward and the task-69 row reconcile (factory merge-confirm 69 → Merged{cdc96b8}) are post-merge operator steps (requirement 6, out of scope); the drive-side am/commit_all/push/PR steps execute on the host and are not exercised here; the strict per-test red→green ordering was not preserved (tests developed alongside the implementation in the scratch workspace — two fixture bugs were caught mid-flight: a global-dedup collision in the store test's second walk and a double merge_confirm packet in the bridge terminal test, both fixed); make-wrapped gates (dedicated target volume) could not run — no docker in the container — the cargo commands are byte-equivalent to the Makefile's.

## Risk

Worst case if shipped: a premature/misdirected merge-confirm on a row whose PR is not actually merged writes only the marker — the row sits AwaitingMerge (poll-only, no claim credit) and self-heals on the next observe (open PR → unchanged Open path; closed → the unchanged closed-PR park); a stale-head confirm still DEFERS loudly with nothing written (gate runs before the guard, pinned). The guard-reason change is log-additive: pre-change parked rows keep their immutable ReviewerDisagreement history and remain foreman-blocked (the block keys on the escalations-row string, unchanged since M4-r2). Non-factory auto-closeout is untouched (the 'ANY repo' pin stays green). Blast radius is the factory-repo merge-close path + the Discord packet surface; no store migration, no registry change, no new walk machinery.

## How to revert

git revert the landed factory(task-73) commit — single additive commit (new enum variant + event arm + packet kind + CLI/bridge verb + foreman gate + docs), no migration and no config flip needed. Pre-application the revert is simply not applying /agent/task-73-recovery (discard the artifacts): /work HEAD 6ced93e is the pre-change tree.

## Visual evidence

```mermaid
flowchart TD
  H["human merges factory PR on GitHub"] --> S{"row state at merge time"}
  S -->|"watch/drive state"| O["next observe: head verify\n(STALE-HEAD gate unchanged)"]
  S -->|"skipped state:\nEscalated/HumanTakeover/\nAwaitingAnswer/AwaitingPlanApproval"| V["factory merge-confirm N\n(CLI or bridge button)\nrecords PrMergedConfirmed{actor}"]
  O -->|"mismatch/absent head"| D["DEFER: loud per-tick warning,\nnothing written (unchanged)"]
  O -->|"no head mismatch"| G{"merge_guard_phase"}
  G -->|"no guard key + no marker"| P["park Escalated{FactoryMergeGuard}\n+ merge_confirm packet (once)"]
  G -->|"EscalationResume OR PrMergedConfirmed\nafter guard key (or marker, no key)"| C
  V --> A["apply: any non-terminal → AwaitingMerge\n(merge-close lane; poll-only, no claim credit)"]
  A --> O
  P -->|"human: resume OR merge-confirm"| G
  C["observe applies merged_closeout\nfrom AwaitingMerge: Merged{sha}\n(sha = merge_sha, head-verified)"] --> M["row Merged; factory Merged arms\nthe fold-forward daemon restart"]
```

