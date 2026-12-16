<!-- factory task 48 · plan-hash d499a0d6115402dfe11b1cf9507efdbbb343618dbab77a2207e0e3d1fe17e79b -->

# Implementation evidence

## Evidence

cargo test --workspace (the make test command; no docker CLI in this runner container, so the Makefile's exact cargo invocation run directly): EXIT=0; 23 test binaries each printed 'test result: ok'; aggregate 588 passed / 0 failed (awk over test-result lines of /tmp/task48-test-full.log). All 8 new/extended P1.3 tests observed green: the_user_testing_reviewer_drives_the_same_round, merge_ready_waits_for_the_user_testing_approval, user_tester_launch_is_readonly_build_capable_and_credential_free, user_tester_prompt_carries_constraints_but_neither_diff_nor_guide, role_launch_and_prompt_branches_user_testing_from_the_code_reviewers, parse_reviewer_user_testing_honest_block_accepted, agent_role_wire_names_and_prompt_files, overhead_stats_buckets_roles_by_exact_production_names. cargo clippy --workspace --all-targets -- -Dwarnings: CLIPPY_EXIT=0. cargo fmt --all -- --check: FMT_CHECK_EXIT=0 (cargo fmt --all rewrote nothing). python3 tomllib over config/repos.toml: discordmod reviewers == [correctness, security, maintainability, user-testing]; factory and discord-bot == [correctness, security, maintainability] — assertions passed. SVG: xml.dom.minidom parse OK; docs/factory/task-48/images copy identical (cmp). Anomalies: (1) first full-suite run failed repo::tests::parses_the_shipped_registry_file with panic line repo.rs:699 matching no version of current source — stale artifact in the warm target dir from the interrupted prior session; after forcing recompilation factory-core ran 49/49 green and the authoritative full run above followed. (2) one transient factory-cli bin-test failure during the parallel rebuild; not reproduced isolated (19/19 ok) nor in the final full run. (3) in-container commit impossible: root, CapEff=0000000000000000, vs uid-1000-owned 755 .git/objects, .git/refs/heads/factory, .git/logs/refs/heads/factory — touch/git-add probes EACCES ('insufficient permission for adding an object to repository database'); setpriv --reuid 1000 -> EPERM; prior run's COMMIT_EDITMSG exists with no ref update and fsck reports its staged blobs missing (pruned). Branch commit rides the drive's commit step: flow.rs:1595-1600 + factory_git::commit_all (add -A + commit, factory-git lib.rs:683-693); task-47 branch = single commit containing impl + docs/factory/task-47/{plan,evidence}.md + images, proving the path. Would-not-catch note: the suite pins parse/launch/gate/bucket behavior in-process — it cannot catch DiscordMod's actual runtime start without credentials (the human_question honest-block is the designed outcome), cannot catch the container permission shape, and cannot verify the PR-body Protected-paths marker (factory PR step).

## Risk

If shipped: every discordmod Tier 2/3 review round gains one build+drive agent run (cost/latency on the shared cargo target volume, bounded by AGENT_TIMEOUT_SECS=6h; concurrent testers serialize on the cargo target-dir lock), and merge_ready blocks until a user-testing approval lands for the head — by design (8A §3: a missing verdict is not an approval); if the DiscordMod backend cannot start without Discord credentials, the round parks on the human_question honest-block finding (loud, not quiet). factory/discord-bot review behavior byte-identical (registry pinned by repo.rs test); Tier 1 unchanged (truncate-first pinned by test); factory-verify/state/exec untouched — their tests pass unmodified. Operator note: the task container's rw .git mounts (objects/refs-branch/logs-branch) are owned by uid 1000 while the container runs as cap-drop-ALL root — in-container commits fail EACCES for every implementer on this host; the drive's commit_all still lands the worktree, but the container shape (add --user 1000:996 or setup-time chown) deserves a fix.

## How to revert

Code: git revert the task-48 impl commit once the drive lands it (pre-merge alternative: reset factory/task-48 to origin/master and drop the worktree changes). Operational escape hatch without a revert: remove 'user-testing' from discordmod's reviewers list in config/repos.toml — a registry edit, live within one poll via the per-tick re-read; Tier 1 was never affected and merge_ready reverts to the three-incumbent-approval predicate.

## Visual evidence

```mermaid
flowchart TD
  CI[CI green at frozen head] --> RS[ReviewStarted]
  RS --> DR[dispatch_round]
  DR --> C[correctness]
  DR --> S[security]
  DR --> M[maintainability]
  DR --> U["user-testing (new): build + start + drive, no source reads"]
  U -. loopback, no secrets .-> APP[(app at frozen SHA)]
  C --> V[verdict rows + findings, frozen head_sha]
  S --> V
  M --> V
  U --> V
  V --> CR[consolidate_round — unchanged]
  CR --> PR["present_ready — readiness() unchanged; discordmod now needs 4 approvals"]
  SA[spot audit walk] -. same role_launch_and_prompt branch .-> U
```

![P1.3 — the user-testing validator joins the review round (committed under pr-assets/user-testing-role/ as well, for the PR-body embed step).](https://github.com/Ajohnson-1/factory/raw/factory/task-48/docs/factory/task-48/images/user-testing-round.svg)

