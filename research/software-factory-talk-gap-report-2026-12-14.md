# What It Actually Takes to Build a Software Factory vs. This Factory — Gap Report

Source reviewed: Tereza Tížková (Factory.com), *What It Actually Takes to
Build a Software Factory*, AI Engineer World's Fair 2026
(`https://ai.engineer/talks/vGCJ7diEtrw-what-it-actually-takes-build-software-factory`,
video `vGCJ7diEtrw`). Compared against this repo as of 2026-12-14. Evidence
is cited as `path` / `path:lines`; absence claims mean "no hit in `crates/`,
`prompts/`, `config/`, `docs/specs/`", not "never happened on the host".

Scope note: the talk describes Factory.com's commercial product (Missions,
Droid, routing as a service) at enterprise scale. This repo is a personal,
single-operator, single-host Rust factory. Comparison is of *mechanisms*,
not product surface — where a divergence is a deliberate decision in
`RewritePlan.md`/AGENTS.md it is marked as such. Talk-side figures (25%
routing savings, 50.8% deferred-context reduction, 16h Mission, validation
at 40%) are vendor-reported with unspecified workloads; treated as claims,
not benchmarks.

## The talk in one paragraph

A software factory runs the whole lifecycle — signal → triage → plan →
execute → validate → iterate — autonomously, built like a team. Three
principles: **agnostic** (works where you work — Slack/GitHub/CLI; bring
your own model, key, machine; automatic model routing that picks the
cheapest model predicted to finish the task, switching on struggle or
provider failure; cache repeated context), **autonomous** (Missions:
orchestrator writes the validation contract *before* implementation;
sequential main workers hand off with fresh context; parallel subagents
inside a worker; two independent validators — a scrutiny validator
(lint/types/tests/code review) and a black-box user-testing validator that
drives the running app via computer use and never reads source; feedback
returns to the start of the loop; runs last hours to weeks), and **always
improving** (a deferred context engine that progressively discloses tool
specs instead of loading the full catalog; a measurable agent-readiness
framework over 8 codebase-hygiene categories; plugins/skills codifying
unwritten team knowledge so the system compounds on its own data). Humans
move up to deciding *what* to build; agents absorb implementation and
coordination. Governance is per-person, per-task permissions that the
system earns trust against.

## Verdict by principle

| Talk mechanism | Here | Verdict |
|---|---|---|
| Whole lifecycle: signal → triage → plan → execute → validate → iterate | Plan→execute→validate→merge→7d outcome watch; front door is a human prompt | **Partial** — missing signal/triage, loop not closed |
| Model-agnostic, BYOK/BYO-machine, works where you work | One `AgentRuntime` trait, one omp adapter; CLI + Discord + GitHub only; single host | **Partial** (agnostic in theory, locked in practice) |
| Routing: cheapest model predicted to finish; switch on struggle/failure; cache economics | No routing, no per-role model choice, no failover; budget *caps disabled* (metric only) | **Absent** |
| Verifiable definition of done; anti-cheating | SHA-bound `merge_ready`, hash-bound plan approval, criteria written pre-implementation — but criteria→evidence binding is LLM-judged prose | **Partial, mechanically strong / semantically weak** |
| Missions: orchestrator + sequential fresh-context workers + parallel subagents + independent validators, weeks-long | Deterministic (non-agent) orchestrator; single implementer stage; reviewers concurrent & independent; bounded ≤3 plan cycles / ≤3 review rounds | **Different shape** |
| Scrutiny validator (lint/types/tests) | In-container `checks` + GitHub required checks + deterministic security triggers | **Present** |
| User-testing validator (black-box, drives the running app) | Nothing drives the app; screenshots/visuals explicitly *never gate* | **Absent** |
| Deferred context engine (progressive tool disclosure) | Inverted: `--no-skills --no-extensions --no-context-files`, MCP truncated to Trilium-only; on-demand pull from Trilium memory | **Absent (avoided by denial, not disclosure)** |
| Agent readiness measurable (8 categories, scored, tracked) | Manual per-repo onboarding preflight; no score, no drift detection | **Partial** |
| Codify team knowledge; compounds on own data | Trilium + shared omp memory + review-guide + eval/OpenJev judge + outcome labels + spot audits | **Present** (strongest area) |
| Governance: per-person/per-task permissions, earned trust | Mechanical per-role egress/mounts/tokens, protected paths; but 100% human plan approval + human merge, forever | **Present, stronger; no trust ladder** |
| Humans choose what to build; agents absorb coordination | True by construction; Discord park packets automate status surfacing | **Present** |

## Where the factory is ahead of the talk's description

- **SHA-frozen verify rounds** (`docs/specs/8A §1`): stale approvals/greens
  are structurally impossible; a missing reviewer verdict is never an
  approval.
- **Scope-drift revocation** (`crates/factory-core/src/plan.rs:53`, 8A §4):
  implementation outside the approved plan mechanically revokes approval
  and forces re-plan — no equivalent stated in the talk.
- **Security escalation ack predicate** (8A §5): Tier-3 findings must be
  explicitly acknowledged; "shown" ≠ "seen."
- **Event-sourced recovery** (M2 exit-proven): lease expiry + crash mid-run
  resumes with exactly one PR; interrupted ≠ failed is first-class.
- **Verification-overhead instrument** (`crates/factory-core/src/repo.rs:137`,
  ≤3× ceiling): the talk's "validation was 40% of a 16h Mission" is an
  anecdote there; here it is a standing, alerting metric.

## Gap report (prioritized, at the end as requested)

### P1 — mechanism gaps

1. **No model routing, per-role model choice, or provider failover.**
   `RepoConfig`/`config/repos.toml` carry no model field; every launch
   mounts the host's `config.yml`/`models.yml` read-only
   (`crates/factory-orchestrator/src/flow.rs:552`) and `omp_argv` passes no
   `--model` (`crates/factory-agent/src/lib.rs:206`). The `AgentRuntime`
   trait (`lib.rs:161`) makes swapping *possible*; exactly one
   implementation exists. The talk's primary economics lever
   (cheapest-predicted-to-finish, switch on struggle) has no analogue.
   Closest instruments: risk tiers (drive *scrutiny*, not model choice)
   and the verification-overhead alert (print-only). The PR-Agent pass is
   the lone counterexample — it alone picks a model, from env
   (`FACTORY_LLM_MODEL`, `compose.yaml:28`), and it is advisory only.
2. **Economics governance is metric-only.** Per-tier budget caps exist but
   enforcement was disabled 2026-12-09 (`crates/factory-core/src/budget.rs:5`);
   planner tokens aren't counted at all (`budget.rs:87`); the local
   endpoint re-sends full context every turn (`budget.rs:79`), so
   prompt-caching economics (the talk's Coinbase point) don't apply
   locally. The talk's prescription — require results for large spend
   rather than cap — is also unimplemented: a ratio *alert*
   (`repo.rs:137`) exists, no results gate at any spend level.
3. **No user-testing validator.** No browser/computer-use/black-box
   behavioral check exists anywhere in `crates/` or `prompts/`. Visual
   evidence "never gates" (`factory-agent/src/lib.rs:703`); UI screenshots
   are decoration. This is precisely the talk's dummy-dashboard failure
   mode, uncovered — and `prompts/qa.md` is a dead legacy Trello prompt
   (no QA role in `AgentRole`), so the gap is total, not partial.
4. **No signal→triage front door; loop not closed.** Tasks originate as
   human prompts (CLI or Discord `/run`), claimed FIFO
   (`ORDER BY id`, `config/repos.toml:11`), max 4 parallel. No
   log/feedback/issue ingestion, no prioritization. The back end partially
   exists — 7-day `OutcomeRegression` watch (`repo.rs:127`,
   `crates/factory-core/src/event.rs:123`) — but observations feed judge
   labels and a status aggregate, never auto-create follow-up tasks or
   re-enter planning.

### P2 — shape gaps (some deliberate)

5. **Mission shape diverges by design.** Orchestration is deterministic
   Rust, not an orchestrator agent (AGENTS.md iron rule 2) — arguably more
   reliable, but there is no decomposition into a chain of sequential
   workers handing off partial product, and no factory-managed parallel
   subagents inside a worker (omp internals only; `--no-extensions`
   pinned). Runs are weeks-*resumable* (leases, parking) but bounded:
   `MAX_PLAN_CYCLES = 3` (`flow.rs:36`), `MAX_REVIEW_ROUNDS = 3` (8A §1).
   Fresh-context-per-stage *is* matched — every run is ephemeral
   `--no-session` in a new container (`factory-agent/src/lib.rs:212`), and
   reviewers already dispatch concurrently, one thread each
   (`crates/factory-orchestrator/src/review.rs:1140`).
   > **Resolved by design decision 2026-12-15:** deliberate divergence, shape kept — see `docs/mission-shape-decision.md` (factory task 53).
6. **Criteria verification is prose, judged by LLMs.** Acceptance criteria
   are written before implementation (matching the talk's validation
   contract) and handed to reviewers (`review.rs:1627`), but nothing
   machine-binds criterion→evidence. `merge_ready` (8A §3) checks
   plan-approval-for-head, CI-green, reviewer approvals, blocking count,
   security acks — never criterion satisfaction directly. Mitigations are
   real (independent read-only reviewers who didn't write the code,
   deterministic checks at `flow.rs:1048`, drift revocation); the residual
   cheating surface is exactly the talk's warning, narrowed but open.
7. **No deferred/progressive context disclosure.** Strategy is denial:
   `--no-context-files --no-skills --no-extensions --no-lsp`
   (`factory-agent/src/lib.rs:217`), Trilium-only MCP staged per launch.
   Fine at today's tiny catalog; blocks the talk's 100+-tool world
   (Figma/Notion/Gmail/Slack schemas) if integrations ever grow. The one
   pull-based analogue present: planner/implementer search Trilium on
   demand (`prompts/planner.md:17`, `prompts/implementer.md:16`).
8. **Agent readiness is manual and one-time.** Onboarding preflight covers
   the talk's factors (reproducible env via runner images, fmt/clippy/test
   as `checks` + `required_checks`, docs/conventions) — as a human-written
   `config/repos.toml` entry (`docs/onboarding/discordmod.md`). No
   8-category score, no pass-rate-over-time, no remediation
   recommendations, no degradation detection when a registered repo's
   hygiene slips (`make eval` env-drift covers runner/policy drift, not
   repo hygiene).

### P3 — deliberate divergences, revisit only if goals change

9. **No trust ladder.** Human approves every plan and performs every merge
   (`README.md:3`, 8A §3) with no graduation path for proven-mechanical
   Tier-1 work. Deliberate and defensible at personal scale; it is the
   hard ceiling on the talk's "autonomous over long horizons" claim.
10. **Skills/plugins not loaded in-container** (`--no-skills`). Knowledge
    compounds via Trilium notes + shared memory files, not via the talk's
    reusable plugin/skill packages reaching the agent as skills. Host
    sessions get skills; task containers don't.
11. **Learning loop is human-mediated.** Eval/judge (`make eval` /
    `make judge`), spot audits every ~10th merge (`review.rs:1441`),
    drift/overhead instruments all *inform the operator*; none auto-amends
    prompts or `review-guide/`. The compounding happens, but through the
    human — consistent with #9.
12. **Surfaces/portability.** CLI + Discord bridge (allowlisted users,
    `crates/factory-discord/src/config.rs:96`) + read-only TUI. No Slack,
    IDE, phone/desktop, or BYO-machine execution; single-host docker is an
    iron rule. Per-person permission granularity beyond an allowlist
    doesn't exist (single-operator assumption).

**Bottom line.** The validation, governance, recovery, and
knowledge-compounding machinery here is at or above the talk's bar — in
places (SHA-bound readiness, drift revocation, ack predicate) stricter
than anything described on stage. The talk's three headline
economics/scale mechanisms — **model routing, black-box user-testing
validation, and deferred context** — plus the **signal→triage front door**
are absent, and budget enforcement being metric-only leaves spending
governed by alerts rather than either caps or results.
