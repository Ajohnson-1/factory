<!-- factory task 48 · plan-hash 1dcc5b014199f8d3dac4dc552131ddcd7e956fa9e5463e4ce1f0034011b64686 -->

# Implementation evidence

## Evidence

Gates run in this container: `cargo test --workspace` → EXIT=0, 'TOTAL passed=588 failed=0' across 23 test-result lines (full log /tmp/test-full.log); the 9 new/extended tests confirmed running by name in the log: tests::parse_reviewer_user_testing_honest_block_accepted ok; tests::agent_role_wire_names_and_prompt_files ok (pins from_name('user-testing')→UserTester, prompt_file()='user-testing.md', from_name('qa')==None); review::tests::the_user_testing_reviewer_drives_the_same_round ok (Tier2 required = 4 in order, Tier1 = [correctness], pending set shrinks per verdict row); review::tests::merge_ready_waits_for_the_user_testing_approval ok (3 approvals → reviewers_approved false AND readiness().ready() false; 4th SHA-bound user-testing approval flips both — factory-verify untouched); review::tests::user_tester_launch_is_readonly_build_capable_and_credential_free ok (RO worktree, registry+target cache volumes, RuntimeLlm+Registry egress, no /review-guide mount, env names exactly CARGO_TARGET_DIR+GIT_TERMINAL_PROMPT, container name factory-task9-user-testing-3); review::tests::user_tester_prompt_carries_constraints_but_neither_diff_nor_guide ok; review::tests::role_launch_and_prompt_branches_user_testing_from_the_code_reviewers ok; sqlite::tests::overhead_stats_buckets_roles_by_exact_production_names ok; repo::tests::parses_the_shipped_registry_file ok. `cargo clippy --workspace --all-targets -- -Dwarnings` → CLIPPY_EXIT=0, 'Finished dev profile' with no warnings (1m13s). `cargo fmt --all -- --check` → FMT-CHECK-CLEAN. `python3 tomllib.load(config/repos.toml)` → discordmod ['correctness','security','maintainability','user-testing'], factory and discord-bot unchanged 3-name lists. `git diff feaa3bc..HEAD --stat -- crates/factory-verify/ crates/factory-core/src/{state,event}.rs crates/factory-exec/ worker.rs scripts/ compose.yaml Makefile Dockerfile` → empty (untouched). `git status` → clean; HEAD == factory/task-48 == 060c055. Visual: pr-assets/user-testing-role/user-testing-round.svg committed, validated as XML. NOT caught by these checks: the live runtime behavior of the role against a real discordmod app (DiscordMod backend startup without credentials is unverifiable from this repo — the prompt's human_question honest-block path is the designed outcome, exercised only post-merge by the operator); the PR-body Protected paths marker and policy-recheck CI job (factory PR step, not run here); docker-path equivalence of the Makefile targets (commands identical, wrapper skipped).

## Risk

Worst case: the discordmod backend cannot start in-container without Discord credentials, so every discordmod Tier 2/3 review round files a human_question honest-block and its merge stays blocked (loud failure per 8A §3 — a missing verdict is never an approval) until an operator resolves it via registry opt-out or a build-recipe follow-up; other repos and all merge-predicate semantics are byte-identical (factory-verify untouched), so blast radius is confined to discordmod round throughput. Secondary: cold-build cost and cargo target-dir lock serialization for concurrent user-testers, bounded by AGENT_TIMEOUT_SECS and existing build behavior.

## How to revert

Single-line config flip: drop "user-testing" from discordmod's reviewers list in config/repos.toml — the daemon re-reads the registry per tick, so the role goes dormant within one poll with no redeploy; full code revert: `git revert 5badd34^..060c055` on factory/task-48 (three factory(task-48) impl commits).

## Visual evidence

```mermaid
flowchart TD
  CI[CI green at frozen head] --> RS[ReviewStarted]
  RS --> DR[dispatch_round → role_launch_and_prompt]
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

![Committed visual (identical copy at pr-assets/user-testing-role/user-testing-round.svg): the user-testing validator's launch shape and round wiring.](https://github.com/Ajohnson-1/factory/raw/factory/task-48/docs/factory/task-48/images/user-testing-round.svg)

