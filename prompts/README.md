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
