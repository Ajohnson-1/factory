<!-- factory task 48 · plan-hash 1dcc5b014199f8d3dac4dc552131ddcd7e956fa9e5463e4ce1f0034011b64686 -->

# Implementation evidence

## Evidence

cargo fmt --all --check → exit 0 (no diff). cargo clean && cargo clippy --workspace --all-targets -- -Dwarnings → exit 0, 'Finished dev profile [unoptimized + debuginfo] target(s) in 1m 24s' (full check, log /tmp/task48-clippy2.log). cargo test --workspace → exit 0; 23 'test result: ok' lines; 588 passed / 0 failed (awk over result lines); 207 'Compiling' lines = pure rebuild from HEAD after clean (log /tmp/task48-test2.log). All 9 P1.3 tests observed green by name: parses_the_shipped_registry_file, the_user_testing_reviewer_drives_the_same_round, merge_ready_waits_for_the_user_testing_approval, user_tester_launch_is_readonly_build_capable_and_credential_free, user_tester_prompt_carries_constraints_but_neither_diff_nor_guide, role_launch_and_prompt_branches_user_testing_from_the_code_reviewers, parse_reviewer_user_testing_honest_block_accepted, agent_role_wire_names_and_prompt_files, overhead_stats_buckets_roles_by_exact_production_names. First-run red was a stale-binary false failure (shared /tmp/omp-target, task-44 contamination): expectation literal [3 names] exists in no branch file, panic line 616 matched pre-commit source, executed binary factory_core-89ed736e… predates the commit; clean rebuild turned it green. python3 tomllib parse of config/repos.toml → exit 0: discordmod reviewers == ['correctness','security','maintainability','user-testing'], factory and discord-bot == 3 entries each. git diff 5badd34~1 5badd34 over the plan's not-touched list → 0 lines. git log: tip 5badd34, 1 commit ahead of origin/master; git status: only the two staged record-doc deletions. Would-not-catch: the suite proves role wiring + gating semantics but runs no live DiscordMod user-test round (backend startup without Discord credentials is the post-merge operator observation, plan verification step 4); and this session's cleanup delta is not on the branch (staged in the index only — commit-permission wall, detailed in summary).

## Risk

If shipped: every discordmod Tier 2/3 review round gains one build+drive agent run (cost/latency on the shared cargo target volume, bounded by AGENT_TIMEOUT_SECS=6h; concurrent testers serialize on the target-dir lock), and merge_ready blocks until a user-testing approval lands for the head SHA — by design (8A §3: a missing verdict is not an approval). If the DiscordMod backend cannot start without Discord credentials (unverifiable from this repo — source not mounted), the round parks on the human_question honest-block finding: loud, not quiet; operator resolves via registry/recipe follow-up. factory/discord-bot review behavior and Tier 1 are unchanged (pinned by repo.rs/review.rs tests). Residual: the stale record docs (pre-re-approval hash) stay on the branch until the drive overwrites them from this verdict, and the two staged deletions sit in the worktree index.

## How to revert

Code: revert commit 5badd34 once the drive lands it (pre-merge alternative: reset factory/task-48 to origin/master). Operational escape hatch without a revert: remove 'user-testing' from discordmod's reviewers list in config/repos.toml — a registry edit, live within one poll via the per-tick registry re-read; Tier 1 was never affected and merge_ready reverts to the three-incumbent-approval predicate. Index-side: the drive can drop the staged record-doc deletions (git restore --staged docs/factory/task-48/) — this session could not, due to the container commit-permission wall.

## Visual evidence

```mermaid
flowchart TD
  CI[CI green at frozen head] --> RS[ReviewStarted]
  RS --> DR[dispatch_round]
  DR --> C[correctness]
  DR --> S[security]
  DR --> M[maintainability]
  DR --> U["user-testing (new)<br/>build + start + drive, no source reads"]
  U -. loopback, no secrets .-> APP[(app at frozen SHA)]
  C & S & M & U --> V[verdict rows + findings<br/>frozen head_sha]
  V --> CR[consolidate_round — unchanged]
  CR --> PR["present_ready — readiness() unchanged;<br/>discordmod now needs 4 approvals"]
  SA[spot audit walk] -. same role_launch_and_prompt branch .-> U
```

![P1.3 — the user-testing validator joins the discordmod review round (committed in 5badd34; identical copy at pr-assets/user-testing-role/ for the PR-body embed step).](https://github.com/Ajohnson-1/factory/raw/factory/task-48/docs/factory/task-48/images/user-testing-round.svg)

