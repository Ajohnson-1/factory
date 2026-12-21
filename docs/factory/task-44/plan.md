<!-- factory task 44 · plan-hash 21fbf7f42e477da4bf1e6ae2a9d545cc595cd92f41de58c8adcf448ee2c864a0 · tier Tier3 -->

# Add per-role model selection and provider failover to agent launches

## Plan

# Per-role model selection + provider failover (gap P1.1, first slice)

## Context (read first)

- Gap report P1.1 (`research/software-factory-talk-gap-report-2026-12-14.md:78-89`): `RepoConfig`/`config/repos.toml` carry no model field; every launch mounts the host `config.yml`/`models.yml` (`crates/factory-orchestrator/src/flow.rs:536-566`, `agent_mounts`); `omp_argv` passes no `--model` (`crates/factory-agent/src/lib.rs:206-226`). The lone counterexample is the advisory PR-Agent pass picking a model from `FACTORY_LLM_MODEL` (`compose.yaml:28`, `crates/factory-agent/src/pr_agent.rs:73`).
- **omp support verified live**: `omp v19.0.1 --help` documents `--model=<value>` (fuzzy or provider-exact `openai/gpt-5.2`); smoke run `omp --model=bogus-model-xyz -p hi --mode json --offline` exits **1** with `Model "bogus-model-xyz" not found` — unknown models fail at process level, which is exactly the failover trigger.
- **Egress bound**: each launch carries exactly one `RuntimeLlm` destination (`flow.rs:687` `llm_egress`, `factory-exec` `spec_violations` caps `runtime_llm` at one host). Failover can therefore only switch among models **reachable through the declared egress** (models served by the same local endpoint, or hosts in `registries`/`egress_allow`). Cross-provider failover requires a human registry egress change — out of scope, documented.
- **Call sites**: `run_role` is called from three places — planner (`flow.rs:2554`), implementer (`flow.rs:2056`, which the CI-fix batch re-enters via `run_implementer_attempt`, `flow.rs:1535`), reviewers (`review.rs:1349`, on worker threads). All three treat `Err` as "interrupted → re-dispatch next tick", so a failover loop inside `run_role` keeps every caller's error taxonomy unchanged.
- **Precedent**: Trilium (`notes/factory`, `omp-memory`) holds no prior model-routing decision — searched "model routing", "--model", "per-role"; only legacy JS-era notes (old daemon had `FACTORY_MODEL` env + per-thread switching, `docs/factory-delta-migration.md:83,116`); the registry is the successor home for that knob. The additive-field pattern follows `RepoConfig`'s own precedent (`deploy_key`, `outcome_watch_days`: `#[serde(default)] Option<T>` keeps pre-existing registry files byte-compatible under strict `deny_unknown_fields`).

## Design

### 1. Registry/config surface — `crates/factory-core/src/repo.rs`

New strict sub-table, resolved per repo, keyed by the existing `AgentRole::from_name` wire names (`planner` / `implementer` / `correctness` / `security` / `maintainability`):

```toml
[repos.models]
planner = "..."        # any subset of the five role keys
implementer = "..."
fallback = ["..."]     # ordered provider-failover chain, repo-wide
```

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCfg {
    #[serde(default)] pub planner: Option<String>,
    #[serde(default)] pub implementer: Option<String>,
    #[serde(default)] pub correctness: Option<String>,
    #[serde(default)] pub security: Option<String>,
    #[serde(default)] pub maintainability: Option<String>,
    #[serde(default)] pub fallback: Vec<String>,
}
```

`RepoConfig` gains `#[serde(default)] pub models: Option<ModelCfg>` (absent = today's behavior, byte-compatible). Two accessors:

- `model_for_role(&self, role: &str) -> Option<&str>` — wire-name lookup; unknown string → `None` (the loader already rejects invented keys via `deny_unknown_fields`).
- `model_chain_for_role(&self, role: &str) -> Vec<String>` — **the policy**: `Some(primary)` → `[primary] + fallback` (deduped, primary first); `None` → **empty vec, even when `fallback` is set**. Failover is insurance for an explicit model commitment; a role without an explicit model runs the host default with no `--model` and no failover — exactly today. An unknown role name → empty.

No parse-time validation of model strings against `models.yml`: the daemon never reads that file (the container gets a staged copy); a typo'd model fails at runtime with `Model ... not found` (exit 1) and the trace records it — the failover trigger, not a parse error.

### 2. Launch surface — `crates/factory-agent/src/lib.rs`

- `OmpLaunch` gains `models: Vec<String>` — the ordered chain; first element is the primary; empty = host default. Launch-recipe philosophy unchanged: the flow resolves it from the registry, the adapter only consumes (module doc lines 165-167).
- `omp_argv(prompt, timeout_secs, model: Option<&str>)`: when `Some`, appends the **single-arg `--model=<value>`** form (verified working; avoids a registry value beginning with `-` being parsed as a separate flag), placed after the fixed flag block, before the `--max-time`/prompt positionals. This stays the single source for argv shape.
- `build_spec` passes `launch.models.first().map(String::as_str)` — only the primary ever reaches argv; the chain is the adapter's runtime business.
- Four `OmpLaunch` literals updated: test fixture `lib.rs:872`, `flow.rs:808`, `flow.rs:842`, `review.rs:1572`.

### 3. Failover policy — inside `OmpAdapter::run_role`

**Policy (the defined switch rule), classified by failure kind:**

```mermaid
flowchart TD
    A["attempt i: omp --model=chain[i]"] --> B{outcome}
    B -->|"Completed / Interrupted"| C["return result (usage summed)"]
    B -->|"Err::Parse (exit 0, gated stream)"| D["return Err — chain stops"]
    B -->|"non-zero exit (RunStatus::Failed: model not found, provider down, auth)"| E["advance to chain[i+1]"]
    B -->|"Err::Launch (docker/spec failure)"| E
    E --> F{more models?}
    F -->|yes| A
    F -->|no| G["exhausted: last Failed result (summed usage) or Launch error naming tried models"]
```

Rationale for the line: **provider-class failures** (launch error, non-zero exit — including the verified `Model not found` exit 1) advance the chain; **model-behavior outcomes** (`Completed`, and `Parse` = exit 0 with a gated/aborted stream, i.e. timeout or malformed verdict) end it — those belong to the flow's existing recovery machinery (plan cycles, review rounds, next-tick re-dispatch), and retrying a 6h-timeout on another model doubles cost without a defined benefit. "Switch on struggle" (quality-triggered) needs a quality signal this slice doesn't have; failure-triggered failover is the minimal honest piece.

Implementation, keeping `run_role`'s signature and the three call sites untouched:

- Extract the chain driver as a pure function (the testable seam — `DockerSandbox` is a unit struct with an inherent `run`, no injection seam):

```rust
enum AttemptOutcome {
    Finished(AgentResult),      // Completed/Interrupted: chain ends
    ProviderFailed(RunUsage),   // non-zero exit: advance; usage accumulates
    ParseFailed(RuntimeError),  // exit 0 gated stream: chain ends, Err
}
fn drive_model_chain<F>(models: &[String], mut run_one: F) -> Result<AgentResult, RuntimeError>
where F: FnMut(Option<&str>) -> AttemptOutcome  // None = host-default attempt when models is empty
```

- `run_role` supplies `run_one`: per attempt, clone the launch with the attempt's model and a **container-name suffix `-m<2..n>`** (docker `--rm` reaps finished containers, but unique names keep traces and cancel handles clean; the trace stem is the container name, so every attempt's redacted trace lands on disk — the audit trail of what was tried), run, write trace, classify. `DockerSandbox::run` errors map to `ProviderFailed`/`Err::Launch` per today's `ExecError` handling.
- **Usage sums across all attempts** into the returned `AgentResult.usage` — budget accounting (12A §10) sees every token burned, including the failed ones. (`Parse` failures drop usage, matching today's `?`-propagation; the trace on disk carries the events.)
- **Exhaustion**: last attempt produced an `AgentResult` (non-zero exit) → return it `Ok` with summed usage (callers' existing `RunStatus::Failed` handling is unchanged); last attempt was a launch error → `Err(Launch)` whose message names the models tried.
- Empty `models` → exactly one attempt with `None` (no `--model` flag) — byte-identical behavior to today for every registry without a `models` table.

### 4. Flow wiring — `crates/factory-orchestrator`

- `planner_launch` (`flow.rs:801`): `models: cfg.model_chain_for_role("planner")`.
- `implementer_launch` (`flow.rs:824`): `models: cfg.model_chain_for_role("implementer")` — the CI-fix batch re-enters through `run_implementer_attempt` (`flow.rs:1535`), so it inherits the chain for free.
- `review::reviewer_launch` (`review.rs:1557`): `models: cfg.model_chain_for_role(role_name)` — `role_name` is already the wire name from the `reviewers` list.
- `effective_spec` status preview: unchanged — `TaskSpec` has no model field and the preview's `command` is empty by design; the pinned model is auditable through the per-attempt traces. Recording the model on `agent_runs` (no such column today) is a follow-up, not this slice.

### 5. Registry file — `config/repos.toml` (protected, declared)

Add a **commented-out** `[repos.models]` example block under the factory entry documenting: the five role keys, `fallback` semantics, the "explicit primary required for failover" rule, and the egress bound (fallback values must be reachable through the repo's declared `registries`/`egress_allow` + the one model endpoint). **No values pinned in this slice** — choosing a model per role is operator policy (depends on host `models.yml` contents and cost preferences); the mechanism ships dark, and the human approving this plan owns any values added. This matches the repo's "the knob sits where the human reads it" convention (cf. the `drift_warn_threshold` comments).

## Files to touch

| File | Change |
|---|---|
| `crates/factory-core/src/repo.rs` | `ModelCfg`, `RepoConfig.models`, `model_for_role`, `model_chain_for_role` + tests |
| `crates/factory-agent/src/lib.rs` | `OmpLaunch.models`, `omp_argv` +model param, `build_spec` wiring, `drive_model_chain` + `run_role` loop + tests, fixture update |
| `crates/factory-orchestrator/src/flow.rs` | chain in `planner_launch`/`implementer_launch` + builder tests |
| `crates/factory-orchestrator/src/review.rs` | chain in `reviewer_launch` + test |
| `config/repos.toml` | commented shape documentation (protected delta) |

Not touched: `factory-cli`, `factory-tui`, `factory-exec`, `factory-store`, `docs/specs/**` (no spec enumerates `RepoConfig` fields; 11A's registry rows remain true — the model is launch argv, not egress/mount policy), `pr_agent.rs` (advisory, own knob).

## Test strategy (failing-then-green, in-container via `make test`)

AGENTS.md iron rule 5: factory-core behavior changes without a failing-then-green test don't exist. `make test` = `cargo test --workspace` in `factory-runner-rust:local` (Makefile:68).

- **factory-core/src/repo.rs** (existing tests module): `[repos.models]` parses (all keys / partial / absent → `None`); an invented key inside the table is a parse failure (`deny_unknown_fields`); `model_chain_for_role` matrix — primary+fallback → `[primary, *fallback]` deduped, fallback-without-primary → empty, unknown role → empty; a registry document carrying the table round-trips.
- **factory-agent/src/lib.rs**: `omp_argv` without model == the current exact argv (the existing `omp_argv_shape` test at :1347 updated for the new signature stays the regression pin); with model → `--model=<value>` present before the prompt positional; `build_spec` command carries the **first** model only; `drive_model_chain` matrix via fake closures — empty chain = one host-default attempt; `Finished` on first attempt stops the chain; `ProviderFailed` then `Finished` returns in declared order with summed usage; `ParseFailed` stops immediately and surfaces the `Err`; all-`ProviderFailed` returns the last `Failed` result with summed usage; launch-error exhaustion `Err`s naming the tried models.
- **factory-orchestrator**: `planner_launch`/`implementer_launch`/`reviewer_launch` carry the chain from a fixture `RepoConfig` with `models`, and empty vec without — using the existing env-fixture staging pattern for `agent_mounts` (flow.rs:4053 `FACTORY_OMP_MODELS` fixture); reviewer test covers two different role names resolving independently.
- Existing suites (planner/implementer/reviewer flows, budget accounting, `spec_violations`) must stay green — `models: vec![]` everywhere except the new tests proves the dark-default.

## Verification evidence

1. `make fmt` + `make clippy` (workspace, `-D warnings`) clean.
2. `make test` green, including every new test above (failing-then-green demonstrated during implementation: each test observed red before its fix).
3. `config/repos.toml` still parses: `cargo test` registry tests include a real-file parse; no behavior change without pinned values.
4. Best-effort operator smoke (implementer container may lack the docker socket): `docker run --rm --entrypoint omp factory-runner-rust:local --model=<bogus> -p hi --mode json --no-session` → expect `Model "..." not found`, exit 1 — proves the in-image omp parses the flag form. Already verified here against omp v19.0.1; if the runner image's omp differs, this check is the operator's.

## Assumptions (approval-gate material)

1. **No model values pinned** in `config/repos.toml` this slice — mechanism ships dark; the human adds values as policy (optionally at approval time).
2. Failover advances **only** on provider-class failures (launch error, non-zero exit); `Parse`/timeout and `Completed` end the chain — model-behavior failures stay with the flow's existing retry machinery.
3. Failover applies **only to roles with an explicit primary model**; `fallback` alone does not arm a host-default role.
4. `--model=<value>` single-arg argv form (verified against omp v19.0.1).
5. Fallback values are constrained by the one-`RuntimeLlm`-egress rule to models reachable through declared egress — documented in the registry comment, not mechanically enforced this slice.
6. `agent_runs` gains no model column; the model actually used is auditable via the per-attempt traces (omp JSONL carries it).
7. `AgentRuntime` trait and `pr_agent` are untouched (the trait has no impls today; pr-agent keeps its env knob).

## Protected-path deltas (Tier 3)

From the factory repo entry's `protected_paths` (`config/repos.toml`):

- `config/repos.toml` — commented shape documentation only.
- `crates/factory-core/**` — `ModelCfg` + accessors + tests.
- `crates/factory-agent/**` — launch/argv/failover + tests.
- `crates/factory-orchestrator/**` — builder wiring + tests.

No other protected path is touched (`scripts/**`, `Makefile`, `Dockerfile`, `compose.yaml`, `docs/specs/**`, workflows: untouched).

## Scope

- `crates/factory-core/src/repo.rs`
- `crates/factory-agent/src/lib.rs`
- `crates/factory-orchestrator/src/flow.rs`
- `crates/factory-orchestrator/src/review.rs`
- `config/repos.toml`

## Protected paths declared

- `config/repos.toml`
- `crates/factory-core/**`
- `crates/factory-agent/**`
- `crates/factory-orchestrator/**`

## Acceptance criteria

- RepoConfig parses an optional strict [repos.models] table (five role keys + fallback, all optional); a registry without the table parses byte-identically to before (existing fixtures/tests green)
- model_chain_for_role: primary present -> [primary, *fallback] deduped; no primary -> empty even when fallback is set; unknown role -> empty; invented key inside [repos.models] fails the load
- omp_argv without a model produces the exact current argv (updated omp_argv_shape test); with a model it includes --model=<value> before the prompt; build_spec passes the chain's first model only
- planner_launch, implementer_launch, and reviewer_launch carry cfg.model_chain_for_role(role) into OmpLaunch.models; empty when the repo has no models table
- Failover: provider-class failures (launch error, non-zero exit) advance the chain in declared order with per-attempt container-name suffix and summed usage across attempts; Completed and Parse outcomes end the chain unchanged; exhaustion returns the last Failed result (summed usage) or a launch error naming the tried models
- make fmt, make clippy (-D warnings), and make test (in-container cargo test --workspace) all green, with each new test failing before its implementation lands
- config/repos.toml diff adds commented shape documentation only — no pinned model values, zero behavior change until a human pins one

## Scope extension (approved drift)

- `crates/factory-cli/src/main.rs`
- `pr-assets/per-role-model-selection/model-failover.svg`

