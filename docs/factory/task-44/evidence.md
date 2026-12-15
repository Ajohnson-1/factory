<!-- factory task 44 · plan-hash 21fbf7f42e477da4bf1e6ae2a9d545cc595cd92f41de58c8adcf448ee2c864a0 -->

# Implementation evidence

## Evidence

cargo fmt --all -- --check → exit 0. CARGO_TARGET_DIR=/tmp/omp-target-task44-verify cargo clippy --workspace --all-targets -- -Dwarnings → exit 0, 'Finished dev profile in 1m 12s', zero diagnostics. CARGO_TARGET_DIR=/tmp/omp-target-task44-verify cargo test --workspace → exit 0; per-crate results: factory-core 53, factory-agent 59, factory-orchestrator 104, factory-cli 19, factory-deploy 83, factory-discord 23, factory-exec 62, factory-git 20, factory-github 47, factory-store 66, factory-tui 45, factory-verify 19 = 600 passed / 0 failed (582 baseline + 18 new: 4 repo.rs, 12 lib.rs, 2 orchestrator launch tests). Failover-trigger probe in this container: omp --model=bogus-model-xyz -p hi --mode json --offline --no-session → prints 'Model "bogus-model-xyz" not found', exit 1 (omp/19.0.1). Stale-artifact diagnosis: the one shared-target failure panicked at crates/factory-core/src/repo.rs:622:9, which in HEAD is a fixture line (the reviewers assert sits at :701) but matches the HEAD~1 layout, and 'user-testing' appears in no file under /work, /home/factory, or any factory/task-44..48 branch (git grep). Failing-then-green red phases for the 18 new tests were recorded by the prior session in docs/factory/task-44/evidence.md (compile-error reds E0609/E0425/E0061 and assert-fail reds before wiring). Would-not-catch: no docker socket here, so real container launch behavior (trace files on disk, --rm reaping, -m2 naming against docker) is exercised only through the pure-function drive_model_chain tests; the omp binary inside factory-runner-rust:local is unverified (probe used this container's omp).

## Risk

Mechanism ships registry-dark: zero behavior change until a human pins [repos.models] values (none pinned; config/repos.toml diff is comments only). If pinned: failover can burn fallback-model tokens on provider-class failures (cost bounded by chain length); a typo'd model string fails at runtime with omp exit 1 and advances the chain (by design, recorded in the per-attempt trace); force-stop removes the base container name (worker.rs DockerSandbox::remove(&run.run_id)), so failover attempts 2+ (-m2+ suffixed) are not killed by the stop path and end at --max-time or natural completion — bounded, traces still land; cross-provider fallback values beyond declared egress are documented-but-not-mechanically-enforced (single RuntimeLlm egress rule).

## How to revert

git revert 8ea5d15 (the single impl commit on factory/task-44). Alternatively, no code revert needed to neutralize behavior: the design is registry-dark — deleting the [repos.models] table from config/repos.toml (or RepoConfig.models) restores byte-identical launches with no --model flag.

## Visual evidence

```mermaid
flowchart TD; A["attempt i: omp --model=chain[i]"] --> B{outcome}; B -->|"Completed / Interrupted"| C["chain ends — result returned, usage summed"]; B -->|"Parse (exit 0 gated stream)"| D["chain ends — Err (flow retry machinery)"]; B -->|"non-zero exit / launch error"| E["provider-class — advance to chain[i+1]"]; E --> F{more models?}; F -->|yes| A; F -->|no| G["exhausted: last Failed result (summed usage) or Launch error naming tried models"]
```

![Committed failover diagram (also at pr-assets/per-role-model-selection/model-failover.svg for the PR embed).](https://github.com/Ajohnson-1/factory/raw/factory/task-44/docs/factory/task-44/images/model-failover.svg)

