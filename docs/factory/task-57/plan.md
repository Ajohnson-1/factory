<!-- factory task 57 · plan-hash 470a39d3145b56448c8c0f2573cc94806ba1fa1adedc8d46befd94122b65e08e · tier Tier3 -->

# Add progressive tool disclosure to omp role launches

## Plan

# Progressive tool disclosure for omp role launches (gap 7, P2)

## Context

Gap report P2.7 (`research/software-factory-talk-gap-report-2026-12-14.md:135`): context bloat is avoided **by denial** (`--no-context-files --no-skills --no-extensions --no-lsp`, `crates/factory-agent/src/lib.rs:206-226`; Trilium-only MCP staged per launch), not by disclosure. Fine at today's tiny catalog; blocks the 100+-tool world if integrations grow.

What I verified **inside a live planner launch container** (this session runs as `factory-task*-planner-*` on `factory-runner-rust:local`, omp 19.0.1):

- The staged `/agent/config.yml` (439 bytes, host copy via `stage_omp_config`, flow.rs:522) carries **no `tools:` keys** → containers run omp defaults `tools.xdev=true`, `tools.xdevDocs=catalog` (omp `settings.md`: `builtins` inlines built-ins only; `catalog` lists devices with docs fetched on demand). The disclosure stance today is **omp defaults + host-config drift**, not factory policy.
- In `catalog` mode the initial context carries the **full description of all 23 Trilium MCP tools** inline (`## MCP Tool Routes` in this launch's own system prompt; JSON schemas already on-demand via `read xd://mcp__trilium_<tool>`). Built-in tool descriptors are inline too — the harness renders them and the factory cannot defer them without per-role `--tools` surgery (out of scope, see Follow-ups).
- The harness **already has the native on-demand mechanism**: xdev mounts discoverable tools as `xd://` devices driven via read/write, specs fetched on demand. What is missing is the factory side: no factory-owned stance, no short tool list the factory controls, no measurement.

Memory checked (per role spec): Trilium `omp-memory/` mirror (`raw_memories.md` read; no prior tool-disclosure decisions — operational facts applied: gates run in-container, traces persist under the traces dir) and `notes/factory/` tree (handoffs/contracts; `notes/README.md`: Trilium canonical for session notes — so this plan lives in the verdict, not a new file). The design below reuses the repo's established **additive-never-fails staging philosophy** (`write_trilium_mcp_config`, flow.rs:496; `load_user_agents_md`, lib.rs:262: missing input = launch proceeds unchanged).

## Design

One atomic unit per launch — the **disclosure unit** — staged or absent together, never half:

1. **Catalog artifact** `prompts/tool-disclosure.md` (new, repo-owned, reviewed like prompts per `prompts/README.md`): a short tool list for the launch surface — the staged MCP servers and their tools, **name + one-line purpose only** (all 23 current Trilium tools), plus the on-demand protocol: *full docs + JSON schema via `read xd://mcp__<server>_<tool>` before first use of a tool; JSON arguments are written to that same `xd://` path*. Built-in tools are **not** re-listed with descriptions (omp renders those inline; re-listing them would be pure duplication).
2. **Factory-owned pin**: the flow stages `disclosure.yml` into the same `/agent` scratch (next to `mcp.json`) pinning `tools.xdev: true` + `tools.xdevDocs: builtins` (target mode: MCP docs/schemas leave the system prompt; the factory block is the advertisement), and `omp_argv` passes `--config /agent/disclosure.yml`. Explicit keys = drift-proof against omp default/host-config changes.
3. **Injection**: new `OmpLaunch.tool_disclosure: Option<String>` (launch-input pattern — flow owns content, adapter consumes) + pure `with_tool_disclosure(prompt, Option<&str>)` mirroring `with_user_agents_md` (lib.rs:299). `run_role` applies it so the final prompt reads `[user AGENTS.md] --- [tool disclosure block] --- [role prompt]`. Single choke point: all three roles go through `run_role` (flow.rs:2056, flow.rs:2554, review.rs:1349).
4. **Degradation (the invariant that keeps this safe)**: catalog file missing/unreadable → no overlay file, no `--config`, no block, argv **byte-identical to today's baseline** (same philosophy as a missing host `mcp.json`). Deploy-lag between merge and image bake therefore cannot strand a launch without MCP advertisement.

```mermaid
graph LR
  A[prompts/tool-disclosure.md<br/>name + one-liner + xd:// protocol] -->|flow reads via prompts_dir| B{catalog present?}
  B -->|yes| C[stage disclosure.yml into /agent scratch<br/>xdev=true, xdevDocs=builtins]
  C --> D[argv += --config /agent/disclosure.yml]
  C --> E[with_tool_disclosure: block above role prompt]
  B -->|no| F[baseline launch, byte-identical to today]
  D --> G[container: short list in context,<br/>full specs on demand via read xd://...]
  E --> G
```

Why this mechanism and not alternatives: the xdev/`xd://` route is the harness's own progressive-disclosure implementation ("the closest mechanism the omp harness supports" — it *is* it); a factory-built catalog MCP proxy would add a server, a mount, and egress surface for zero gain. `--tools` per-role subsets would cut the largest inline chunk (built-in descriptors) but change **callability**, and the `--tools` × MCP-tool interaction is unverified — deliberately deferred (Follow-ups). Prompt injection (not `--append-system-prompt`) follows the one established standing-context convention in this codebase (`with_user_agents_md`; lib.rs:236-238 documents why: argv pins `--no-context-files`, standing context rides the prompt).

## Files to touch

- `prompts/tool-disclosure.md` (new) — the catalog artifact. Content verified in-container against the staged Trilium surface (the implementer's own container lists the same `mcp__trilium_*` tools) and against `omp --help` for the protocol wording.
- `prompts/README.md` — one row/paragraph documenting the artifact (prompts are versioned artifacts per that file).
- `crates/factory-agent/src/lib.rs` — `OmpLaunch.tool_disclosure` field; `with_tool_disclosure`; `run_role` wiring; `omp_argv(prompt, timeout, overlay: Option<&str>)` appending `--config <path>` when `Some`; `build_spec` passes `Some("/agent/disclosure.yml")` iff `tool_disclosure.is_some()` (atomic-pair invariant); tests.
- `crates/factory-orchestrator/src/flow.rs` — staging helper (reads `tool-disclosure.md` from `prompts_dir`; writes `disclosure.yml` to the task scratch; returns `Some(block)`/`None`, additive); wired into `planner_once`, the implementer drive (flow.rs:1466 region), and `reviewer_prompt`/review dispatch so every `run_role` call site sets the field. Exact plumbing left to the implementer as long as the invariant holds: **overlay + `--config` flag + block all-or-nothing**.
- `crates/factory-orchestrator/src/review.rs` — reviewer launch attaches the block (prompts_dir already in scope at review.rs:1602-1608).

Not touched: `crates/factory-exec` (`spec_violations` unchanged — see Safety), `pr_agent.rs` (not an omp launch: `sh -c` script, no `/agent` mount — stays baseline by construction), `config/repos.toml`, `Makefile`, docs/specs.

## Tests + token-delta measurement

**In-container via `make test` (deterministic, no docker/model):**

1. `tool_disclosure_block_budget` — `include_str!` the shipped `prompts/tool-disclosure.md` into the test (build fails if the artifact vanishes): estimated tokens (bytes/4, documented approximation) ≤ 800; contains every current Trilium tool name; contains the `xd://` protocol lines; contains **no JSON-schema text** (`inputSchema`, `"type": "object"`) — pins "short list, no specs inlined".
2. `tool_disclosure_growth_100_tools` — synthetic catalog at the talk's 100+-tool scale: ≤ 24 estimated tokens per added tool. Pins the deferred property: an added integration costs one catalog line in the initial context, not a schema.
3. `with_tool_disclosure` degradation — `None`/blank catalog returns the prompt unchanged (mirrors the `with_user_agents_md` tests); composition order pinned.
4. `omp_argv_shape` updated — `--config` present iff overlay passed; baseline argv unchanged otherwise. `build_spec_golden` updated; new test: pinned launch still passes `factory_exec::spec_violations` (extends the existing assertion pattern at lib.rs:1339).
5. Staging pairing (flow tests) — catalog present ⇒ scratch gains `disclosure.yml` with the pinned keys and the block is returned; catalog absent ⇒ nothing staged, `None`, argv byte-identical.

**In-container live evidence (implementer verdict, not make test):** two trivial-prompt launches from inside the implementer container (which *is* the runner image, with `/agent` auth + runtime-LLM egress): (a) baseline argv, (b) argv + overlay + block, same trivial prompt; compare `usage.totalTokens` from the `--mode json` stream (`extract_run_usage`/jq). The delta isolates the fixed-context tool surface (prompt-independent). Expected direction: disclosed ≤ baseline (MCP descriptions leave the system prompt, replaced by a ≤800-token block) — exact number is the implementer's evidence, not a claim here. **Functional probe**: launch (b) prompted to use the Trilium memory tools must discover and successfully call one via the factory block alone (tool-call events in the stream) — proves `xd://` dispatch works in `builtins` mode without omp's catalog rendering.

**Post-merge operator measurement (documented, not a gate):** the next real planner/implementer/reviewer runs book `tokens` in `agent_runs` (`store.finish_run`, flow.rs:2555-2566); compare per-role totals against the pre-change baseline via the existing usage surface (`budget.rs`/store `usage()`, per-stage split pinned by `token_breakdown_separates_per_stage_usage`).

## Safety — spec_violations and egress are untouched, by construction

- The overlay rides the **existing** `/agent` scratch mount (`agent_mounts`, flow.rs:536) — no new `Mount`, no new env assignment, no new egress destination; `build_spec` output differs only in `command`.
- `spec_violations` (factory-exec lib.rs:365-549) judges mounts, cache volumes, env names/assignments, worktree shape, container name, non-empty command, and egress destination shapes — it never inspects omp argv flags, so `--config` cannot weaken it; a new unit test pins an empty violation list for pinned launches anyway.
- Egress policy: the overlay is a local file; no network change. The disclosure block is prompt text with no secrets; trace redaction (`write_trace`) is unaffected.
- Failure modes are all safe-side: overlay merge semantics wrong → the live A/B probe fails loudly before merge (fallback below); catalog file missing → baseline launch; wrong tool name in catalog → recoverable `device not found` on an `xd://` read, tools remain callable.

## Assumptions (approval gate reviews these)

1. **`xdevDocs: builtins` is the target pin**; if the functional probe shows MCP tools are not discoverable/callable from the block alone, the slice **falls back** to pinning `xdevDocs: catalog` (factory-owned explicit stance, same tests, block ships as the role-facing short list) and `builtins` mode is recorded as a follow-up pending harness verification. The fallback keeps every acceptance criterion except the mode itself.
2. Token estimator is bytes/4 (documented approximation in tests); the live trivial-launch A/B is the authoritative delta.
3. The catalog is role-agnostic (all roles get the same staged MCP surface today); per-role tool guidance is a follow-up.
4. Trilium tool names are pinned to the staged server's current surface (23 tools); drift is recoverable and refreshed when the catalog is reviewed / the runner image rebuilt.
5. Built-in tool descriptors stay inline — harness-rendered; deferring them needs `--tools` subsets, out of scope.

## Follow-ups (explicitly not in this slice)

- Per-role `--tools` subsets (planner/reviewer read-only tool sets) — the largest remaining inline chunk; requires verifying the `--tools` × MCP-tool interaction first.
- Dynamic catalog discovery (derive the MCP list from the staged server instead of a static file).
- A line in `docs/specs/11A` recording the disclosure stance (specs are protected; deliberately skipped to keep this slice minimal — flag to the human if desired).

## Memory & notes applied

- Trilium `omp-memory/` mirror (`raw_memories.md`): no prior tool-disclosure decision exists; reused operational facts (in-container gates, trace corpus, `make test` surface).
- Trilium `notes/factory/`: handoff/contract conventions; `notes/README.md` (Trilium canonical for session notes) — hence no new repo note files; this plan rides the verdict.
- Repo patterns reused: additive staging (`write_trilium_mcp_config`), prompt-injection standing context (`with_user_agents_md`), launch-recipe field pattern (`OmpLaunch`), spec-gate test pattern (lib.rs:1339).

## Scope

- `crates/factory-agent/**`
- `crates/factory-orchestrator/**`
- `prompts/**`

## Protected paths declared

- `crates/factory-agent/**`
- `crates/factory-orchestrator/**`

## Acceptance criteria

- prompts/tool-disclosure.md exists and lists the staged Trilium MCP surface (every current tool, name + one-line purpose) plus the on-demand protocol (read/write xd://mcp__<server>_<tool> for full docs + JSON schema); prompts/README.md documents the artifact
- Every role launch through OmpAdapter::run_role carries the disclosure block in its initial context (pure with_tool_disclosure + run_role wiring tested), and the block contains no inlined JSON-schema text
- When the catalog is present, the launch stages the disclosure overlay (tools.xdev: true + tools.xdevDocs pin) into the /agent scratch and passes it via --config in argv; when the catalog is absent, argv and prompt are byte-identical to the pre-change baseline (staging-pairing + degradation tests)
- spec_violations returns an empty violation list for both baseline and pinned launches (new unit test), and build_spec adds no mounts, env assignments, or egress destinations (golden spec test)
- make test is green in-container with the new tests: shipped-catalog budget (<=800 estimated tokens), 100-tool growth bound (<=24 estimated tokens/tool), degradation, updated omp_argv_shape, staging pairing
- In-container live evidence in the implementer verdict: trivial-launch A/B token measurement (baseline argv vs overlay+block argv) showing disclosed fixed-context tokens <= baseline, plus a functional probe proving a disclosed launch discovers and successfully calls a Trilium MCP tool via the factory block alone; if the probe fails, the recorded fallback (catalog-mode pin) ships with the same tests and builtins mode is noted as a follow-up

