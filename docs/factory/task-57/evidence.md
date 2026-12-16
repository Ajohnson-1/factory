<!-- factory task 57 · plan-hash 470a39d3145b56448c8c0f2573cc94806ba1fa1adedc8d46befd94122b65e08e -->

# Implementation evidence

## Evidence

Gates (run in-container; this container IS the runner image the Makefile targets — no docker CLI inside it, so cargo runs directly): `cargo test --workspace` → 592 passed / 0 failed across 23 suites (incl. new tool_disclosure_block_budget, tool_disclosure_growth_100_tools, with_tool_disclosure_prepends_block_and_degrades_to_identity, build_spec_disclosure_overlay_is_atomic_and_spec_clean, tool_disclosure_staging_pairs_overlay_and_block, tool_disclosure_staging_absent_or_blank_catalog_is_baseline); `cargo clippy --workspace --all-targets -- -Dwarnings` → 0 errors/warnings; `cargo fmt --all --check` → clean. Live probes (omp 19.0.1, production argv shape, trivial prompt, fixed context = first assistant turn input+cacheRead from --mode json usage): baseline 9114 (reproduced twice, A/A2); explicit catalog pin 9114 (±0); builtins pin 10130 (+1016); inline pin 12746 (+3632); SHIPPED catalog pin + block 9786 (+672 = the 2295-byte block). Functional probe (builtins pin and shipped config, two runs): model discovered mcp__trilium_get_help_toc / mcp__trilium_search_icons from the factory block alone, `read xd://…` docs + `write xd://…` dispatch, tool_execution_end isError=false both calls, final text 'CALLED mcp__trilium_search_icons OK'. Commit attempt: `git add -A` → 'insufficient permission for adding an object' (CapEff 0000000000000000; objects dir owned 1000:996; setpriv --reuid 1000 → setresuid EPERM) — commit delegated to daemon commit_all. Would-not-catch: token splits are provider/cache-state dependent at measurement time (the fixed-context totals are the stable quantity, reproduced ±0 across reruns); probes used a trivial prompt, not real role prompts (block is role-agnostic); no multi-launch soak; the daemon-side commit/push path executes on the host and is not exercised here.

## Risk

Worst case: every planner/implementer/reviewer launch carries the block + overlay once the daemon runs this code — a malformed overlay would fail launches loudly at omp startup (visible in traces, never silent), and the measured ongoing cost is +672 fixed-context tokens per launch. No secrets in either artifact (catalog is prompt text, overlay is two config keys); spec_violations, egress, mounts, and env are byte-identical to baseline (pinned by build_spec_disclosure_overlay_is_atomic_and_spec_clean); the degradation path (missing catalog → baseline launch) is tested.

## How to revert

Revert the factory(task-57) commit, or operationally delete prompts/tool-disclosure.md: stage_tool_disclosure then returns None and every launch is byte-identical to the pre-change baseline (tested degradation path — no flag needed).

## Visual evidence

```mermaid
graph TD; A[prompts/tool-disclosure.md<br/>23 tools + xd:// protocol] -->|flow reads via prompts_dir| B{catalog present?}; B -->|yes| C[stage disclosure.yml into /agent scratch<br/>xdev: true, xdevDocs: catalog — measured context-neutral]; C --> D[argv += --config /agent/disclosure.yml]; C --> E[with_tool_disclosure block<br/>user AGENTS.md — block — role prompt]; B -->|no| F[baseline launch, byte-identical to today]; D --> G[container: short tool list in context,<br/>full docs + schema on demand via read/write xd://...]; E --> G
```

![Disclosure-unit flow + measured fixed-context matrix (baseline 9114 / catalog 9114 / builtins 10130 / inline 12746 / shipped 9786); same SVG committed at pr-assets/tool-disclosure/disclosure-unit.svg for the PR embed step.](https://github.com/Ajohnson-1/factory/raw/factory/task-57/docs/factory/task-57/images/disclosure-unit.svg)

