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
| Foreman diagnosis | [foreman.md](foreman.md) | active (15A P1) |
| Foreman Q&A | [foreman_answer.md](foreman_answer.md) | active (15A P2) |
| Test/QA | [qa.md](qa.md) | legacy-unused (board-era; no M3 role) |
| User-testing | [user-testing.md](user-testing.md) | active (P1.3 slice; discordmod opt-in) |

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

The foreman roles (15A) are orchestrator-side, not task roles: their
runs get no repo mount, and their machine-read shapes live in
`crates/factory-foreman` (`ForemanVerdict`, `parse_foreman`), not
`crates/factory-agent`. `foreman_answer.md` emits prose, not a verdict
block — its final message IS the answer.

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
- The class/severity judgment layer (definitions, PASS/FAIL, edge rules,
  examples, ignore-lists, versions) is `review-guide/rubric.md`, mounted
  at `/review-guide` for every reviewer run.

## Roles with no prompt file

**Deterministic checks** (fmt/clippy/test, from the repo registry) are
orchestrator-run container commands (`factory-exec` + the repo's
`checks`) — there is no LLM role to prompt, so they have no role prompt
document here.

## Scoring hook (C-M11) — built

These files are the unit of prompt change for re-scoring: diffing a prompt
file identifies exactly which role's behavior changed, so the C-M11 scorer
re-scores that role against the new prompt version. It is now built:

- **Scorer:** `scripts/replay_reviewers.py` (run it via `make replay`).
  For one reviewer role it replays the OLD prompt (`--old-ref`, default
  `master`) and the NEW prompt (working tree) over the same frozen cases —
  inline diff + plan, no checkout — through the omlx reviewer-class endpoint
  (`FACTORY_LLM_API_BASE` / `FACTORY_LLM_MODEL`), and scores both sides
  against the historically recorded reviewer outcome.
- **Gate (`make replay ARGS='--role security'`):** KEEP iff
  `new_overall >= floor` **and** capability passes did not drop (the
  anti-mask hard rule — an aggregate cannot mask a lost detection).
  `--min-score FLOAT` is an absolute bar; the default `baseline` is the
  legacy `eval-run` semantics (score dropped = don't keep). Exit 0 KEEP /
  1 REJECT / 2 infrastructure. The TSV report (`eval/replay-report-*.tsv`,
  gitignored) pins the instrument: model, old/new prompt blob SHAs,
  case-file hash, role, min_score, gate verdict.
- **Reviewer roles only.** `--role` resolves mechanically from the prompt
  diff (`auto`); planner / implementer / qa changes, nothing changed, or
  several reviewer prompts changed all exit 2. Implementer replay is not
  attempted (the plan's `spot_audit_pass` remains the high-fidelity
  in-pipeline path).
- **Cases:** `eval/replay-cases.jsonl` (committed, curated sign-off — only
  `curated: true` cases are scored). Two groups: **capability** (a past
  blocking-finding round — the reviewer must re-file it) and **known-good**
  (a clean merge — the reviewer must NOT over-flag). Extend from full store
  history with `make replay-harvest ARGS='--export eval/laya-*.jsonl'`.
- **Not in CI:** the gate is a pre-merge operator act (spawns cost money);
  the weekly `factory-eval` scan stays the judge-drift canary.

Bounded fidelity: replay calls the role prompt without the omp container
(no worktree tools, no Trilium) — an identical handicap for old and new, so
the DELTA is fair; absolute capability claims are bounded by this.
