# pi-modulator research → factory modulation plan — 2026-12-23

Source studied: [`PathGuided/pi-modulator`](https://github.com/PathGuided/pi-modulator)
(GPL-3.0, JavaScript/TypeScript, ~9.6k LOC; cloned at depth 1 and read
end-to-end: `extensions/modulator.ts`, `src/engine.mjs`, all 12 `src/`
primitives, `schema/profile.schema.json`, both bundled profiles, the three
`skills/*/SKILL.md`, `scripts/ab.mjs`, the PG17 example). This file is the
research record + build order; no factory code changes yet.

## 1. How pi-modulator works (verified)

**Thesis.** Coding models fail in different ways (one model patches files
through `bash` heredocs, another truncates writes, another reads one file
per turn). One shared prompt for every model wastes tokens and can
interfere with models that don't share the failure. So: a JSON *profile*
matched to the active `provider/model` carries the behavioral policy, and a
runtime engine watches the agent loop and intervenes only on observed
failure patterns.

**Layers:**

1. **Profile** — `pathguided-modulator-profile/v1` JSON, strict schema
   (`additionalProperties: false`), SHA-256-pinned, loaded from id/path/URL.
   Zero executable code: no JS, no shell, no user regexes. Sections:
   `match` (provider/model selector + aliases), `compute_bounds` (per-role
   thinking-level ceilings — lowering only, never raising), `composition`
   (budgets: `max_turn0_tokens: 350`, `max_nudges_per_turn: 2`,
   `shared_completion_refusals: 1`), `calibration` (free-text model track
   record / review tendency — first-class data), `rules[]`, `provenance`.
2. **Rules** — declarative: `id`, `primitive` (18 built-ins), `role`
   (ambient/build/review/both), `mode` (ambient | task_contract),
   `priority`, `when` (difficulty, language runtime, scope footprint, task
   kind, repo features), `pathway` (7 injection channels:
   `turn0_system_rule`, `runtime_plumbing`, `tool_result_nudge`,
   `completion_gate`, `fresh_context_subsession`, `native_tool_contract`,
   `assistant_prefill`), `max_doses`, `cooldown_turns`, `params`,
   `templates` (`{{var}}` interpolation only).
3. **Engine** (`src/engine.mjs`, deliberately Pi-free) — a per-session
   state machine over turns / tool calls / tool results / completions.
   Per-rule dose counters + cooldowns, per-turn nudge budget, shadow mode
   (`MODULATOR_SHADOW=1` records `wouldHaveFired` telemetry, injects
   nothing), structured event log (`acted`, `wouldHaveFired`, `events[]`).
4. **Primitives** (pure detectors, one module each) — edit-anchor mismatch
   helper + overlapping-edit folding, partial-write (truncation) recovery,
   missing-path inventory, shell-patch guard (heredoc/`sed -i`/`perl -pi`
   file writes), serial-lookup stop + parallelize-serial-tools, pre-commit
   hygiene, green-checkpoint tracker (regression after a passing run),
   stuck-repair pivot (identical failure cycles), env fact sheet (frozen
   turn-1 host/toolchain/git summary, ≤480 chars, ≤400 ms), junior protocol
   gate, review inspection nudges, review verdict gates, turn-0 rules.
5. **Completion gates** — `modulator_complete_build` /
   `modulator_complete_review` tools: the agent must submit a structured
   summary/findings/verdict; the engine evaluates gates (verification
   commands actually executed, findings well-formed, verdict consistent
   with evidence) and may **refuse — at most one refusal per run**.
   Artifacts (Requirements-to-Test matrix, plan, certification) are written
   to a scratch dir *outside the checkout*, so the agent cannot edit its
   own grader.
6. **Skills** — three SKILL.md packages (`modulator-spec`,
   `modulator-build`, `modulator-review`): spec.md format (Overview &
   Scope / Shared Contracts / `REQ-*` / Acceptance & Verification), build
   protocol (parallel discovery → pre-edit test matrix on medium/hard
   specs → native edits only → verified completion), review protocol (read
   full changed files, audit caller seams outside the diff, run live
   probes, structured findings + pass/needs-fix verdict).
7. **A/B harness** (`scripts/ab.mjs`) — tasks.json manifest, vanilla vs
   profiled arms (+ optional review→repair phase), `git archive` export of
   HEAD into an isolated temp dir outside the output tree, `GH_TOKEN` /
   `GITHUB_TOKEN` stripped from the child env, grading scripts kept outside
   the target repo (`$AB_TASK_DIR`), check-report grading, summary TSV +
   self-contained `report.html` + `proof-bundle.zip`.

**Design principles worth stealing:**

- Behavioral policy is **data** (schema-validated, pinned JSON), not prompt
  prose or plugin code; swapping policies when model weights change needs
  no code edit.
- **Match the policy to the active model** — per-model failure modes, not
  one prompt for all.
- **Ambient silence**: guards inject nothing until a failure pattern is
  observed (keeps provider KV caches valid, zero overhead on clean runs).
- **Doses + cooldowns + per-turn budget**: guards cannot become noise.
- **Shadow mode**: measure `wouldHaveFired` before ever acting.
- **Evidence-gated completion**: structured verdicts, executed verification,
  bounded refusals — "done" is proven, not claimed.
- **Grader isolation**: artifacts and grading live outside the checkout the
  agent can write.

**Reported evidence** (their numbers, not ours): PG17 system-versioned
temporal tables A/B, n=1, `deepseek/deepseek-flash`: vanilla 26/28 grader
FAIL (9 verified defects) vs profiled 28/28 PASS (0 defects), at +$0.85 API
cost (+47%); profiled run used 95 native edits vs vanilla's 559 bash calls.

## 2. Mapping onto the factory (ground truth, verified in-tree)

### What the factory already has that this slots into

| pi-modulator concept | factory counterpart | evidence |
| --- | --- | --- |
| profile matched to `provider/model` | per-role model pin + failover chain `[repos.models]` (P1.1), registry re-read every tick | `config/repos.toml:200-235`, `crates/factory-agent/src/lib.rs:205-209` |
| policy as pinned, validated data | registry load is strict (`deny_unknown_fields`), per-tick re-read, no restart | `config/repos.toml` header, 11A §2 |
| role prompts as versioned artifacts | `prompts/*.md` repo-owned, spawn message embeds them, C-M11 replay gate scores prompt changes | `prompts/README.md`, `scripts/replay_reviewers.py:1-20` |
| completion/verdict gates | verdicts parsed + schema-validated (`parse_planner` / `parse_implementer` / `parse_reviewer`), findings bound to `factory_core::finding`, missing verdict ≠ approval | `crates/factory-agent/src/lib.rs:923-1075`, 8A §1 |
| ambient telemetry | every role run emits a JSONL trace (prompts, tool calls, outputs, model, usage) = the trace format AND the run gate | `crates/factory-agent/src/lib.rs:94-101, 242-256` |
| A/B harness with isolated arms | C-M11 reviewer replay: frozen cases, old-vs-new prompt arms, KEEP iff `new_overall >= floor AND capability non-regression` | `scripts/replay_reviewers.py:1-20` |
| grader isolation / token stripping | egress allowlists, `spec_violations`, protected paths, containers hold no GitHub credential, push is daemon-only | 11A §2, `crates/factory-exec/src/lib.rs:205-211` |
| skill packages staged read-only | `skills/` → `/skills` ro mount, `--no-skills` pin, catalog listed in role prompt (P3.10) | `skills/README.md`, `crates/factory-agent/src/lib.rs:285+` |
| eval corpus for authoring policies | `make eval` / `make judge` (laya corpus + OpenJev judge) / `make prod-tranche` (G9 sampled production tranche) / alignment loop (G2) | `Makefile:25-85`, `scripts/judge_openjev.py` |

### What does NOT transfer, and why

1. **The Pi extension itself.** The factory launches **omp**, not Pi, and
   the launch surface is deliberately pinned: `--no-extensions
   --no-skills --no-rules --no-context-files --no-lsp`
   (`crates/factory-agent/src/lib.rs:242-256`, "no host or repo settings
   can steer a role"). pi-modulator's real-time `tool_call` /
   `tool_result` hook interception has no counterpart in that argv.
   Unpinning is a 11A/13A security decision, not an implementation detail.
2. **The JS engine as a runtime component.** "No Node.js" is a
   non-negotiable; any engine we build is Rust in-tree.
3. **The code itself.** GPL-3.0. The factory repo carries no LICENSE file
   and is the owner's private tree — borrowing *design* (rule shapes, gate
   semantics, schema structure, harness discipline) is clean; verbatim code
   transfer would raise licensing questions. Everything below is a
   from-scratch Rust/portable-semantics implementation; the research record
   above is the attribution.
4. **Ambient/chat mode.** Every factory role launch is already a
   task-scoped run (pi-modulator's `task_contract` mode); there is no
   ambient chat session to guard. The ambient/shadow distinction maps to
   *shadow launches* (resolve + record, don't inject), not to a mode.

### The actual gap pi-modulator fills

The factory's behavioral policy today is **static per role**: one
`prompts/*.md` for all models, no per-model failure-mode awareness, no
evidence cross-check on verdicts (the implementer's `evidence` is a free
string; `visuals` are validated but decorative — `lib.rs:973-985`), no
measurement of which failure modes the pinned models actually exhibit.
`[repos.models]` ships dark (no pins), so per-model policy has had no hook
point until now. pi-modulator supplies the missing pattern: **per-model
behavioral policy as validated data, enforced orchestrator-side, measured
through the existing eval loop before it ever changes a launch.**

## 3. Plan

Each phase ends green (`make build` + `make test` + `make clippy`
in-container) before the next starts. Behavior changes need a
failing-then-green test (AGENTS.md §5); new states/events go through the
event enum, never side channels (§2).

### P0 — Research record (this file)

Done. Decision point for the owner: which phases to fund.

### P1 — Modulation profile registry + prompt-level sections (no behavior change by default)

New repo-owned policy tree `modulation/`:

- `modulation/schema.md` — the profile format (factory-flavored
  `factory-modulation-profile/v1`): `profile_id`, `version`, `match`
  (role + model id/glob, resolved from the P1.1 chain), `calibration`
  (review-tendency text), `sections` (bounded prompt blocks with token
  budgets), `gates` (P2 declarations), `provenance`. Strict serde
  `deny_unknown_fields` — an invented key fails the registry load, never a
  dropped pin (same doctrine as `[repos.models]`).
- `modulation/profiles/*.json` — seeded empty or with one
  experimental profile; SHA-256 recorded in a `modulation/lock.toml`,
  verified at load (pi-modulator's pinning discipline).
- `modulation/**` added to the factory repo entry's `protected_paths` —
  guard policy is policy: a task PR touching it must declare the delta and
  pass `factory approve` (13A §2 doctrine applied to ourselves).

New crate `factory-modulation` (workspace member; deps: factory-core,
serde):

- load + validate + pin-check profiles; resolve `(role, model)` → profile
  via `model_chain_for_role`'s effective primary;
- render the matched sections into a spawn-message block with a hard token
  cap (pi-modulator's `composition.max_turn0_tokens` ≈ 350 as the default
  ceiling);
- **shadow mode is the default**: `[repos.modulation] shadow = true`
  resolves the profile and records it (run row + trace annotation) but
  injects nothing — measurable before any launch changes.

Registry: `[repos.modulation]` sub-table in `config/repos.toml`
(`enabled`, `shadow`, `profile_dir`), re-read every tick like the rest of
the registry.

Tests: loader (valid/invalid/pinned-mismatch), match resolution incl.
role-without-pin = no profile, budget cap, shadow-injects-nothing.

### P2 — Evidence-gated verdicts (mechanical, orchestrator-side)

Port the *semantics* of pi-modulator's completion gates into the factory's
existing verdict pipeline — enforcement stays where the factory's doctrine
puts it (orchestrator + state machine), not in the agent:

- **Implementer evidence gate**: add `checks_run: Vec<String>` to
  `ImplementerVerdict` (lenient parse, like `visuals`). Orchestrator
  cross-checks against the repo's declared `checks` in `repos.toml`: a
  `done` verdict whose `checks_run` is empty or disjoint from the repo gate
  commands is refused — **at most one refusal per run** (pi-modulator's
  `shared_completion_refusals: 1`), then re-dispatch through the existing
  retry machinery or park `Escalated` (budget-gate precedent, 12A).
  New event variants via the event enum (`ImplementGateRefused` or
  reuse of the existing refusal/re-dispatch events if they cover it —
  check `factory_core::event` first).
- **Reviewer verdict gates** (from `src/review-gates.mjs`, factory terms):
  - `changes` verdict asserting a runtime/semantic defect with no
    verification evidence in the run trace → refuse once, re-dispatch;
  - findings citing only test/evidence files with the production path
    untraced → refuse once (the "trace prod from test flaw" gate);
  - blocking-severity finding demoted to a limitation → refuse once.
  Refusal = the verdict does not bind; the round re-runs. This is 8A
  doctrine ("a missing verdict is not an approval") extended to
  *malformed-evidence* verdicts.
- **Complexity-gated test matrix** (from `junior_protocol.mjs`): plans over
  a size/requirement threshold (their 4 000 chars / 5 REQs → factory
  picks its own constants from plan-length distributions) must carry a
  `REQ-*` → check mapping; the implementer verdict references matrix rows.
  The plan format gains `## Requirements` (`REQ-1`…), `## Shared
  Contracts`, `## Acceptance & Verification` sections — mirroring
  pi-modulator's spec-parser structure so the gates are machine-checkable.
  `prompts/planner.md` + `parse_planner` updated in the same change.

Tests: one failing-then-green test per gate (refusal fires, refusal budget
enforced, clean verdicts pass untouched, shadow mode records without
refusing).

### P3 — Behavior telemetry: harvest failure modes from traces

The factory already records tool calls per run; pi-modulator's primitives
are detectors over exactly that stream. Port the *detection rules* as pure
Rust functions (no runtime hooks needed — post-hoc analysis):

- shell file-patching (`cat <<EOF >`, `sed -i`, `perl -pi`, inline
  interpreters writing files) vs native edit/write calls;
- serial single-file-read streaks;
- edit-anchor mismatch streaks on the same file;
- truncated writes / partial-write signals;
- pre-commit hygiene signals (conflict markers, debug leftovers in the
  diff);
- green→regression cycles (tests passed at commit N, failed at N+1).

Deliverable: `scripts/harvest_behaviors.py` (or a Rust bin — owner's
call; python matches `scripts/judge_*.py` precedent) reading the JSONL
traces → per-model behavior dataset in `eval/` → judgable through the
existing `make judge` / alignment loop. This is the factory's answer to
pi-modulator's 28-scenario evaluation: **author profiles from our own
production traces, not from someone else's model benchmark.**

Shadow-mode measurement closes the loop: with P1's shadow runs + P3's
harvest, we can quantify "would the modulation section have changed
anything" per model before flipping `shadow = false`.

### P4 — A/B arm: profiled-vs-vanilla through the C-M11 gate

`scripts/replay_reviewers.py` already implements the arm discipline
(frozen cases, old-vs-new, KEEP iff score ≥ floor AND capability
non-regression). Extend it (or add `scripts/ab_modulation.py` reusing its
case format):

- arm dimension: profile-on vs profile-off (P1 sections + P2 gates),
  same frozen cases, same judge instrument (pinned rubric — the
  instrument-pinning doctrine, G6);
- the reviewer replay covers P2's reviewer gates directly; implementer
  gates need a live-run arm (replay is inline-diff-only today) — scope
  that as a one-off proof run instead, pi-modulator PG17-style: one hard
  DiscordMod task, vanilla vs profiled, external grader kept outside the
  worktree, artifacts + patch + cost table committed under `docs/`.

KEEP gate semantics unchanged — a modulation profile is a prompt/policy
change and is kept or rejected by the same bar.

### P5 — (owner decision, deferred) runtime guards in task containers

Only if two things both become true: omp grows a tool-call hook/extension
API, and the owner relaxes the `--no-extensions` pin under 11A/13A review.
If ever built: the P3 detectors are already pure Rust functions, reusable
as a staged, read-only extension; dose/cooldown/nudge-budget semantics
come straight from the engine research. **Not planned, not promised.**

## 4. Non-goals

- Porting the Pi extension or the JS engine (harness mismatch, no Node).
- Unpinning `--no-extensions` / `--no-skills` (security decision, P5 only).
- Copying GPL-3.0 code into the tree (design borrowing only; attribution
  lives in this file + §1).
- A second policy channel outside the registry (the orchestrator owns
  workflow; profiles are data the flow resolves, nothing else reads them).

## 5. Open questions for the owner

1. Which phases to fund: P1+P2 are the core (policy data + evidence
   gates); P3 is the measurement loop that makes profiles trustworthy;
   P4 is the acceptance gate. P5 stays deferred.
2. Seed profiles: author one experimental profile from existing trace
   data (P3 first?), or start with a calibration-only profile (review
   tendency text per model — the cheapest borrow, ships inside P1)?
3. Implementer gate strictness: refuse-and-rerun (costs tokens, mirrors
   pi-modulator's one-refusal budget) vs warn-and-record (instrument,
   per the M6 P2 "drift rate is an instrument, not a gate" precedent)?
   Recommendation: refuse-once for reviewer evidence gates (defect
   detection is the gate's whole point), instrument-only for the
   implementer `checks_run` gate until P3 data says otherwise.
4. Plan-format upgrade (`REQ-*` / Shared Contracts / Acceptance &
   Verification in `prompts/planner.md`): adopt now (P2 depends on it for
   the matrix gate) or keep the current free-form plan and gate only on
   `criterion_checks` (already binding)?

## 6. Verification note

Research claims in §1 were read from the cloned tree (commit at depth 1,
2026-12-23); §2 factory facts cite `path:lines` in this checkout. No
factory behavior was changed by this document.