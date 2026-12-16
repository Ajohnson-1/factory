<!-- factory task 44 · plan-hash 21fbf7f42e477da4bf1e6ae2a9d545cc595cd92f41de58c8adcf448ee2c864a0 -->

# Implementation evidence

## Evidence

This session, fresh container, cargo 1.100.0/rustc 1.100.0 (no docker present; make's in-container recipes reproduced via cargo with a DEDICATED fresh target dir per the shared-CARGO_TARGET_DIR cross-contamination caveat recorded in Trilium note lmnoeqUm8qCf): `cargo fmt --all -- --check` → exit 0. `CARGO_TARGET_DIR=/tmp/task44-target cargo clippy --workspace --all-targets -- -Dwarnings` → exit 0, 'Finished dev profile [unoptimized + debuginfo] target(s) in 1m 25s', zero diagnostics. `CARGO_TARGET_DIR=/tmp/task44-target cargo test --workspace` → exit 0; all 12 crate results 'test result: ok', 600 passed / 0 failed total (582 baseline + 18 new: 4 repo.rs models tests, 12 factory-agent argv/build_spec/drive_model_chain/attempt-name tests, 2 orchestrator launch-chain tests) — matches the prior session's per-crate breakdown 53/59/104/19/83/23/62/20/47/66/45/19 exactly. Failover trigger re-probed live: `omp/19.0.1 --model=bogus-model-xyz -p hi --mode json --offline --no-session` → 'Model "bogus-model-xyz" not found', exit 1 — the exact provider-class failure that advances the chain. Audit: git diff feaa3bc..HEAD reviewed hunk-by-hunk against the plan (all match); config/repos.toml diff is 38 comment lines with zero non-comment additions (verified by grep); all four OmpLaunch literals carry models (compiler-enforced). Git state: HEAD 916cdec == factory/task-44 tip, tree clean. Would NOT catch: no docker in this container, so the actual `make test`/`make clippy` in-container runs and real container launch/failover behavior (docker spec rejection, trace staging on disk, egress enforcement, force-stop interaction) are unexercised here — the failover loop is verified through its pure closure-driven tests plus argv construction, and the in-image omp flag form only via the exit-1 probe.

## Risk

Mechanism ships registry-dark: zero behavior change until a human pins [repos.models] values (none pinned; config/repos.toml diff is comments only). If pinned: failover can burn fallback-model tokens on provider-class failures (cost bounded by chain length); a typo'd model string fails at runtime with omp exit 1 and advances the chain (by design, recorded in the per-attempt trace); force-stop (DockerSandbox::remove on the base run_id) does not kill failover attempts 2+ (-m2… suffixed names) — they end at --max-time or natural completion, traces still land per attempt; cross-provider fallback values beyond the declared single RuntimeLlm egress are documented in the registry comment but not mechanically enforced.

## How to revert

git revert 8ea5d15 (the single implementation commit on factory/task-44; 916cdec touches only the factory record docs). No code revert needed to neutralize behavior: the design is registry-dark — deleting the [repos.models] table (or RepoConfig.models) restores byte-identical launches with no --model flag.

## Visual evidence

```mermaid
flowchart TD; A["attempt i: omp --model=chain[i]"] --> B{outcome}; B -->|"Completed / Interrupted"| C["chain ends — result returned, usage summed"]; B -->|"Parse (exit 0 gated stream)"| D["chain ends — Err (flow retry machinery)"]; B -->|"non-zero exit / launch error"| E["provider-class — advance to chain[i+1]"]; E --> F{more models?}; F -->|yes| A; F -->|no| G["exhausted: last Failed result (summed usage) or Launch error naming tried models"]
```

![Committed failover diagram (also at pr-assets/per-role-model-selection/model-failover.svg for the PR embed).](https://github.com/Ajohnson-1/factory/raw/factory/task-44/docs/factory/task-44/images/model-failover.svg)

