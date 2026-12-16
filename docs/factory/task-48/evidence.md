<!-- factory task 48 · plan-hash 1dcc5b014199f8d3dac4dc552131ddcd7e956fa9e5463e4ce1f0034011b64686 -->

# Implementation evidence

## Evidence

Gates on the committed tree (worktree == HEAD 03fc8d1, git status clean): `cargo test --workspace` → 588 passed, 0 failed (factory-agent 48, factory-core 49, factory-orchestrator 107, factory-store 66, factory-verify 19, factory-deploy 83, factory-exec 62, factory-github 47, factory-discord 23, factory-git 20, factory-tui 45, factory-cli 19). New tests run by name, all ok: parse_reviewer_user_testing_honest_block_accepted; review::tests::the_user_testing_reviewer_drives_the_same_round (required_roles Tier2 = 4 in order, Tier1 = [correctness], pending set shrinks per verdict); merge_ready_waits_for_the_user_testing_approval (3 approvals → reviewers_approved false + readiness().ready() false; 4th SHA-bound approval flips both); user_tester_launch_is_readonly_build_capable_and_credential_free; user_tester_prompt_carries_constraints_but_neither_diff_nor_guide; role_launch_and_prompt_branches_user_testing_from_the_code_reviewers; sqlite::tests::overhead_stats_buckets_roles_by_exact_production_names (user-testing → verification bucket). `cargo clippy --workspace --all-targets -- -Dwarnings` → clean. `cargo fmt --all -- --check` → exit 0. tomllib parse of config/repos.toml: discordmod ['correctness','security','maintainability','user-testing'], factory and discord-bot unchanged 3-name lists. `git diff feaa3bc..HEAD`: no factory-verify, state.rs, event.rs, worker.rs paths (grep exit 1); prompts/qa.md deleted, zero remaining qa.md refs. Would NOT catch: live DiscordMod start/drive behavior — this container has no Discord credentials and no docker; the role's runtime outcome (approve vs honest-block human_question when the backend refuses to start without secrets) first becomes observable on the first discordmod Tier 2/3 round after deploy, which is the plan's designed post-merge observation, not a gate this PR can run.

## Risk

Worst case: discordmod Tier 2/3 merges gain a fourth SHA-bound required approval; if the backend cannot start in-container without credentials, those rounds block loudly on the human_question finding (8A §3: missing verdict is not an approval — no silent pass, no merge_ready weakening). Blast radius confined to discordmod: Tier 1 unchanged (truncate-first), every other repo's reviewer set unchanged, factory-verify/state/exec untouched. Round-budget pressure routes through the existing fix-batch + MAX_REVIEW_ROUNDS cap.

## How to revert

Revert commits 5badd34 and 03fc8d1 on factory/task-48. Surgical opt-out without any code revert: drop "user-testing" from discordmod's reviewers list in config/repos.toml (registry edit; 8A §3 semantics then never demand its verdict).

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
  C & S & M & U --> V["verdict rows + findings<br/>frozen head_sha"]
  V --> CR[consolidate_round — unchanged]
  CR --> PR["present_ready — readiness() unchanged;<br/>discordmod now needs 4 approvals"]
  SA[spot audit walk] -. same role_launch_and_prompt branch .-> U
```

![User-testing round flow (committed visual).](https://github.com/Ajohnson-1/factory/raw/factory/task-48/docs/factory/task-48/images/user-testing-round.svg)

