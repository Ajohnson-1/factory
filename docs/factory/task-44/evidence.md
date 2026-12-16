<!-- factory task 44 · plan-hash 21fbf7f42e477da4bf1e6ae2a9d545cc595cd92f41de58c8adcf448ee2c864a0 -->

# Implementation evidence

## Evidence

Fresh-build gates (after invalidating a stale pre-task-44 cache in /tmp/omp-target — first run's factory-agent binary had 47 tests and zero drive_model_chain symbols per strings; fixed via `find crates -name '*.rs' -exec touch {} +`): (1) `cargo fmt --all --check` → exit 0. (2) `cargo clippy --workspace --all-targets -- -Dwarnings` → exit 0, all 12 factory crates re-checked (12 'Checking factory-*' lines), zero warnings. (3) `cargo test --workspace` → exit 0; 600 unit tests, 0 failed (factory-agent 59, factory-core 53, factory-orchestrator 104, factory-deploy 83, factory-exec 62, factory-store 66, factory-github 47, factory-discord 23, factory-git 20, factory-tui 45, factory-cli 19, factory-verify 19); all 18 new task-44 tests observed by name passing: 9× drive_model_chain matrix, models_subtable_absent_partial_and_full_parse, models_table_rejects_invented_keys, model_chain_for_role_matrix, models_table_roundtrips_through_toml, omp_argv_with_model_pins_the_single_arg_form, build_spec_passes_only_the_chain_primary_to_argv, attempt_container_name_suffixes_from_the_second_attempt, planner_and_implementer_launches_carry_the_registry_model_chain, reviewer_launch_carries_the_role_model_chain_independently. (4) Mergeability: `git merge-tree --write-tree origin/master 916cdec` → exit 0 clean; full merge + `cargo test --workspace` in a scratch clone → exit 0, 0 failed (factory-core 55, factory-orchestrator 106 — master's task-46 tests coexist). (5) Teeth (scratch clone, /work untouched): removing the `--model=` push from omp_argv → `cargo test -p factory-agent` FAILED with 3 failures (omp_argv_shape, omp_argv_with_model_pins_the_single_arg_form, build_spec_passes_only_the_chain_primary_to_argv). (6) Real-file parse: scratch binary → parse_registry(/work/config/repos.toml) → 3 entries (discordmod, factory, discord-bot), models-table=false on all. (7) Both committed SVGs well-formed (python xml.dom.minidom): docs/factory/task-44/images/model-failover.svg, pr-assets/per-role-model-selection/model-failover.svg. (8) `git status --porcelain` empty; HEAD=2562e98. What these checks would NOT catch: no live docker/omp run here (no socket) — the real `Model "..." not found` exit-1 failover trigger, per-attempt trace files under -m2/-m3 container names, and cancel-handle cleanliness are verified only at unit level (drive_model_chain matrix), not end-to-end; the green merge reflects master at 2eb396d, not future master movement.

## Risk

Mechanism ships dark — verified no [repos.models] table in any config/repos.toml entry, so every launch is byte-identical to pre-change until a human pins a model. Worst case after pinning: a bad model fails at runtime (omp exit 1) and fails over through the declared chain with usage summed into the budget row — blast radius confined to that repo's launches; a failure-kind misclassification would spend fallback attempts the policy intended to leave to the flow's retry machinery. Cross-provider fallback beyond declared egress is not mechanically enforced (documented in the repos.toml comment); the one-RuntimeLlm-destination spec gate remains the hard bound.

## How to revert

Code: git revert the task-44 merge commit on master (or discard the branch pre-merge — the factory owns push/merge). Operational flip with no code revert: delete or comment the [repos.models] table in config/repos.toml — model_chain_for_role then returns empty vecs and every role runs the single host-default attempt with no --model flag, exactly today's behavior.

## Visual evidence

```mermaid
flowchart TD
    A["attempt i: omp --model=chain[i]<br/>container name -m<i> from attempt 2"] --> B{"outcome"}
    B -->|"Finished: Completed or Interrupted"| C["return Ok, chain ends<br/>usage = burned + this attempt"]
    B -->|"ParseFailed: exit 0 gated stream"| D["return Err, chain ends<br/>usage dropped, trace on disk"]
    B -->|"ProviderFailed: non-zero exit<br/>model not found, provider down, auth"| E["advance to chain[i+1]<br/>usage accumulates"]
    B -->|"LaunchFailed: docker or spec error"| E
    E --> F{"more models?"}
    F -->|yes| A
    F -->|no| G["exhaustion by LAST attempt class:<br/>Failed result -> Ok with summed usage<br/>Launch error -> Err naming tried models"]
```

![Committed failover diagram (also at pr-assets/per-role-model-selection/model-failover.svg)](https://github.com/Ajohnson-1/factory/raw/factory/task-44/docs/factory/task-44/images/model-failover.svg)

