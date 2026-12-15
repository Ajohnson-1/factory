<!-- factory task 44 · plan-hash c9a585426b9f0b3002eb2b8eb5854ad871f8bc42d6d882d5b1ab47ac0c2c3d56 -->

# Implementation evidence

## Evidence

Red phases (each before its implementation): `cargo test -p factory-core` -> 13 compile errors (E0609 'no field models', E0599 no method model_chain_for_role/model_for_role), exit 101; `cargo test -p factory-agent` -> 29 errors (E0425 drive_model_chain, E0433 AttemptOutcome, E0061 omp_argv arity), exit 101; orchestrator launch tests FAILED with `left: []  right: ["m-plan", "m-fb"]` before builder wiring. Green: `cargo test -p factory-core` 53 passed / 0 failed; `-p factory-agent` 59 passed; `-p factory-orchestrator` 104 passed; `cargo fmt --all -- --check` clean; `cargo clippy --workspace --all-targets -- -Dwarnings` exit 0; `cargo test --workspace` 600 passed / 0 failed, exit 0 (baseline 582 + 18 new). omp failover trigger probe (omp v19.0.1 in this container): `omp --model=bogus-model-xyz -p hi --mode json --offline --no-session` -> 'Model "bogus-model-xyz" not found', exit 1. Shipped config/repos.toml still parses: the parses_the_shipped_registry_file test (reads the live file) is green. Commit attempts: `git add` -> 'insufficient permission for adding an object to repository database /home/factory/factory/.git/objects', exit 128; harness commit tool (draft taken all 8 paths, 1103 lines) -> RuntimeError "git apply write blob: Could not create named temp file in '.../objects'". Diagnostics: /proc/self/uid_map '0 100000 65536', CapEff/CapBnd 0, /proc/mounts ro base + rw at .git/objects, .git/worktrees/task-44, .git/refs/heads/factory, .git/logs/refs/heads/factory; objects+refs dirs 1000:996 755; ctime 2026-12-15 15:23:25 on both; task-45 reflog shows a successful in-worktree commit at 06:00:08 the same day. Would NOT catch: no live model/provider call was made (no values pinned; the failover loop is proven against fake closures plus the exit-1 probe), and no real docker chain launch ran (no docker socket in this container) — per-attempt container-name suffixes and trace stems are unit-proven only; the Makefile's in-container gate recipes were unreachable here, so the identical cargo commands ran directly in this task container.

## Risk

Nothing committed or pushed, so the shipped blast radius today is zero. If the work is applied after the environment is fixed: failover can burn fallback-model tokens when a primary fails (cost, bounded by the operator-pinned chain length); a typo'd model string fails at runtime with exit 1 and is recorded in the per-attempt trace — no parse-time validation, by design; the mechanism is registry-dark (no [repos.models] values in config/repos.toml), so behavior is unchanged for every repo until a human pins one. One known bounded gap carried from the approved design: force-stop's `docker rm -f` names the base run id, so a failover attempt 2+ deep (-m2 suffix) is not killed by the stop path and ends at --max-time or natural completion.

## How to revert

No commit exists on the branch, so revert is a no-op. If a recovery run commits and the change ships: `git revert` the factory(task-44) impl commit. The mechanism is registry-dark — deleting the [repos.models] table from config/repos.toml (or the models field from RepoConfig) restores today's behavior with no launch-argv change.

## Visual evidence

```mermaid
flowchart TD
    R["[repos.models] registry table<br/>planner/implementer/correctness/security/maintainability + fallback"] --> C["model_chain_for_role(role)<br/>[primary]+fallback deduped — explicit primary required"]
    C -->|"no primary / no table"| H["empty chain = host default<br/>no --model flag (byte-identical to today)"]
    C -->|"chain non-empty"| A["attempt i: omp --model=chain[i]<br/>container -m<i> suffix from attempt 2"]
    A --> O{"outcome"}
    O -->|"Completed / Interrupted"| K["chain ends — result returned<br/>usage summed across attempts"]
    O -->|"Parse — exit 0 gated stream"| P["chain ends — Err<br/>(flow's existing retry machinery)"]
    O -->|"non-zero exit / launch error"| N["provider-class — advance"]
    N --> M{"more models?"}
    M -->|yes| A
    M -->|no| E["exhausted: last Failed result (summed usage)<br/>or Launch error naming the tried models"]
```

