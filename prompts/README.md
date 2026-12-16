# Factory stage prompts (repo-owned)

These are the **authoritative role instructions** for each LLM role the
factory daemon runs. They are repo-owned, versioned artifacts: a prompt
change is a normal code change — reviewed, committed, and (with C-M11)
re-scored like code. The daemon's flow (`factory-orchestrator`) seeds
every role run by launching `omp` headless through
`factory-agent::OmpAdapter`, with the matching file below plus the
per-run inputs (task prompt, approved plan + hash, constraints) embedded
in the spawn message.

**Authority rule:** when your spawn message points you at one of these
files, that document is your authoritative role specification and it
**overrides your harness role defaults**. If your harness role prompt
says something different, this document wins.

## Role → prompt file

| Role | Prompt file | Status |
| --- | --- | --- |
| Plan | [planner.md](planner.md) | active (M1) |
| Implement | [implementer.md](implementer.md) | active (M1) |
| Correctness review | [correctness.md](correctness.md) | active (M3) |
| Security review | [security.md](security.md) | active (M3) |
| Maintainability review | [maintainability.md](maintainability.md) | active (M5) |
| Test/QA | [qa.md](qa.md) | legacy-unused (board-era; no M3 role) |

All active prompts speak the same contract: inputs are the spawn message
plus the repo mounted at `/work` (reviewers: read-only, checked out at
the round's frozen head SHA), and the final message ends with exactly
one fenced ` ```json ` verdict block. The schemas live in
`crates/factory-agent` (`PlannerVerdict`, `ImplementerVerdict`,
`ReviewerVerdict`, `parse_planner`, `parse_implementer`,
`parse_reviewer`) and their tests pin the parsing. Reviewer findings
bind to `factory_core::finding::Finding` (`reviewer_findings`) and the
severity/class vocabularies are the 8A §2 enum wire names; the security
checklist is `docs/specs/8A-verification-contracts.md` §5, embedded in
`security.md` as the role procedure.

## Shared launch-surface artifacts

Not role prompts — artifacts the flow stages into every omp role launch:

| Artifact | File | Status |
| --- | --- | --- |
| Tool disclosure (gap 7) | [tool-disclosure.md](tool-disclosure.md) | active |

- [tool-disclosure.md](tool-disclosure.md) — the progressive tool
  disclosure catalog: the staged MCP surface (every Trilium tool, name +
  one-line purpose, no inlined JSON schemas) plus the on-demand protocol
  (`read`/`write xd://mcp__<server>_<tool>` for full docs and dispatch).
  The flow (`factory-orchestrator::flow::stage_tool_disclosure`) reads it
  from `prompts_dir`, stages the pinned `tools.xdev` / `tools.xdevDocs`
  overlay into the task's `/agent` scratch, and the block is injected
  above every role prompt by `factory_agent::with_tool_disclosure`
  (paired with the `--config` overlay flag in `build_spec` — atomic).
  Missing/unreadable catalog = no overlay, no block, baseline launch.
  Budget pinned by `tool_disclosure_block_budget` in
  `crates/factory-agent` (≤ 800 estimated tokens, every current tool
  name, the protocol lines, no schema text). Reviewed and versioned
  like the role prompts above: a catalog change is a normal code change.

## Ownership split (single sources of truth)

- `crates/factory-core/src/state.rs` (`apply`) is authoritative for
  **state transitions and gate logic** — the daemon advances state from
  recorded events; gate semantics are pipeline behavior, not role
  behavior.
- The verdict JSON schemas in `crates/factory-agent` are authoritative
  for the **machine-read result shape**; each prompt file here states
  the role-side copy of that shape.
- Each role file is authoritative for that role's **inputs, procedure,
  evidence rules, and prohibitions**.
- `crates/factory-agent/src/lib.rs` tests pin the verdict parsing in
  sync with the prompts' output contracts.

## Roles with no prompt file

**Deterministic checks** (fmt/clippy/test, from the repo registry) are
orchestrator-run container commands (`factory-exec` + the repo's
`checks`) — there is no LLM role to prompt, so they have no role prompt
document here.

## Scoring hook (C-M11)

These files are the unit of prompt change for re-scoring: diffing a
prompt file identifies exactly which role's behavior changed, so the
C-M11 scorer can re-score that role's tasks against the new prompt
version. (C-M11 itself is out of scope here — this tree only establishes
the artifacts and the spawn wiring.)
