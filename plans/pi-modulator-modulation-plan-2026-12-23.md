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
- **Match the policy to the active model** — *contested by the source's
  own data (§9.3)*: the 420-run swap test found own-profile ≤ swapped ≈
  generic (all NS; CI rules out an own-profile advantage > +2.1 pp),
  while the *generic* structural packet — zero mid-run rules — beat
  stock by +32.9 pp (robust, p < 1e-7). Build-side model-specific fit
  is an open question per the source (20-pair pilot: own 13/20 <
  swapped 15/20). What transfers is structure — spec assembly, verdict
  format, consistency gates — not per-model prose.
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

- **Implementer evidence gate** (amended per §9.5, 2026-12-23): add
  `checks_run: Vec<String>` to `ImplementerVerdict` (lenient parse,
  like `visuals`). Orchestrator cross-checks `checks_run` against
  **tool calls actually executed in the run trace** (P3 telemetry
  records them), never the verdict's self-report — an agent-written
  string is gameable (BenchJack arXiv 2605.12673; Cursor's 2026 audit:
  63% of Opus 4.8's SWE-bench Pro resolutions retrieved the fix rather
  than derived it; DebugML harness-level cheating). The bar is not the
  repo's declared `checks` alone: 48 of 51 Workhorses guidance-fixed
  bugs had *already passed* the repo's existing suite, so the gate also
  requires diff-covering new/updated tests (pi-modulator's
  `require_new_test_file` analogue). A `done` verdict whose
  trace-executed checks are empty or disjoint from the repo gate
  commands, or with no new test covering the diff, is refused — **at
  most one refusal per run** (pi-modulator's
  `shared_completion_refusals: 1`), then re-dispatch through the
  existing retry machinery or park `Escalated` (budget-gate precedent,
  12A). Refusal messages must cite the specific missing locus (the
  `{{missing_…}}` pattern): models cannot find their own errors, only
  correct them when told where (Huang et al. ICLR 2024; Chen & Shu
  2024; Tyen et al. 2024). New event variant via the event enum
  (`VerdictGateRefused`; §8.3 verified none exists today), per
  non-negotiable §2.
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

Amendments from the §9 audit (2026-12-23):

- Split **first-pass approvals from post-dissent-round approvals**: the
  tranche holds 146 verdicts / 34 tasks with only 10 unanimous — the
  state machine gates on `blocking == 0` (state.rs:263), not unanimity,
  so 45 non-approving verdicts coexisted with advance. The modulation
  question differs in each.
- **Join verdicts against run traces** — the P2 `checks_run`
  verification consumes this join.
- The revert/follow-up classification exists only in free-text `summary`
  strings today (no structured field; 0 of 60 tranche summaries match
  /revert/i) — demand a structured classification in the laya export
  before building the approved-then-patched metric on it (§9.7).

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
change and is kept or rejected by the same bar. The capability
non-regression condition is not boilerplate: guidance carries a measured
2.8% pass→fail reversal risk (14/503 paired runs passed unguided and
failed under guidance — extra verification/repair turns break working
code, §9.4). A profile that trades reversals for gains fails the gate.

### P5 — (owner decision, deferred) runtime guards in task containers

~~Only if omp grows a tool-call hook API~~ — **premise corrected 2026-12-23
(§8.1): omp already ships it.** `tool_call` (block / replace input /
trusted `additionalContext`), `tool_result` (content/details/isError
overrides), `setThinkingLevel`, and `registerTool` are documented omp
ExtensionAPI surface — pi-modulator's extension is built on the same
package family (`@oh-my-pi/pi-coding-agent`). The only remaining gate is
the owner relaxing the deliberate `--no-extensions` pin (task-53/57/63
plan records document the denial strategy) via the established staged,
read-only, discovery-pinned pattern (P3.10 `/skills` precedent) under
11A/13A review. If ever built: the P3 detectors are pure Rust functions
reusable as post-hoc analyzers regardless; the in-container guard would
be a staged extension carrying dose/cooldown/nudge-budget semantics from
the engine research. **Not planned, not promised.**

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
   P4 is the acceptance gate. P5 stays deferred. **Funding floor
   (§9.9):** if the owner funds one phase only, it is P1's structural
   sections + P2's verdict-format/consistency gates — the generic
   structural packet (zero mid-run rules) is the single strongest lever
   in the source's data (+32.9 pp, robust); P3's habit detectors and P5
   are the least-evidenced parts of the plan.
2. Seed profiles: author one experimental profile from existing trace
   data (P3 first?), or start with a calibration-only profile (review
   tendency text per model — the cheapest borrow, ships inside P1)?
   (§7 addendum, 2026-12-23: answers this — the fleet's only model is
   Qwen4, pi-modulator ships no Qwen profile, and PathGuided's Qwen4
   data says author *structural* sections + calibration notes, not
   model-specific prose.)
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
5. (§8.1, 2026-12-23) P5's premise was corrected: omp **already ships**
   the hook surface pi-modulator needs (`tool_call`/`tool_result`
   interception, `setThinkingLevel`, `registerTool`). The live question is
   whether to explore a staged, read-only guard extension (the `/skills`
   P3.10 pattern: pinned path, ambient discovery stays pinned off) under
   11A/13A review — or keep `--no-extensions` pinned and stay
   prompt/orchestrator-side only.

## 6. Verification note

Research claims in §1 were read from the cloned tree (commit at depth 1,
2026-12-23); §2 factory facts cite `path:lines` in this checkout. No
factory behavior was changed by this document. §7 was added the same day
after the first push, in response to the owner question "how does this
relate to Qwen4 instead of DeepSeek Flash?" §8 was added the same day in
response to "what else isn't as deeply researched?" — it audits the plan
for shallow spots and records what deeper research found, including one
corrected premise (§8.1) and one data-quality finding (§8.5). §9 was
added the same day as a counter-research audit (external literature +
re-read of PathGuided's primary pages + tranche re-derivation); its
§9.9 amendments were applied to the plan body in place the same day
(§1, §3 P2/P3/P4, §5 Q1, §6, §7.4, §8.6) — §9 is retained as the review
record, the body above as the current plan.

## 7. Addendum — Qwen4-specific evidence (2026-12-23, post-first-push)

The plan as first written treated model-specific profiling as deferred
P3 work and never checked what is known about the model the factory
actually runs. This addendum closes that gap. Three sources: PathGuided's
two Qwen4 evaluations, a scan of the factory's own archived traces, and
the factory's outcome-regression corpus.

### 7.1 The fleet's only model is Qwen4; pi-modulator ships no Qwen profile

- `compose.yaml:45-46` sets the daemon-wide default
  `FACTORY_LLM_MODEL=Qwen4-35B-A3B-8bit` (omlx at `192.168.0.7:8088`);
  `[repos.models]` ships dark (no pins), so **every role runs Qwen4**.
- All model references across the 217 archived role traces in
  `/mnt/coldStorage/factory-traces` (305 MB) are `Qwen4-35B-A3B-8bit`
  (32,977 occurrences; zero other models).
- The pi-modulator tree contains **zero Qwen references**; both bundled
  profiles target DeepSeek V4.1 Flash (official + Isoquant ZDR routes).

Consequence: P1's seed profile cannot be adapted from theirs. It must be
authored for Qwen4 — or, per §7.2, authored *structurally* so the
model-specific part stays small.

### 7.2 What PathGuided's Qwen4 evaluations found

**Spec Gym era-2, `PG-MOD-2026-12-06-QWEN4`** (`qwen4-35b-a3b:xhigh`,
102 runs/arm, 306 isolated sandbox runs):

- Build 60.0% full / 83.7% clean (36/43 non-timeout; 20/21 = 95.2% on
  Dev); Review 61.5% full (24/39).
- **Qwen4 was the Build near-control: 0 active v8 Build overrides.**
  Model-aware modulation changed nothing on their Qwen4 build arm — the
  DeepSeek-style build guards were not what moved Qwen4's build numbers.
- **Review is where modulation paid**: v8 review calibration
  (`ownRecord(over-pass)` + demoted-finding interception) lifted
  bug-catch recall 37.0% → 51.9% (+14.9 pp over vanilla, +22.3 pp over
  uniform v7). The vanilla/weak-calibration failure mode: *"Qwen4
  frequently logged real defects as non-blocking notes while approving
  defective PRs"* (bug recall 10/27 and 8/27).
- Deliberation tail: 17 wall-clock build timeouts, completed-build p50
  759.1 s, 80.1% of tokens beyond 100k context across 1,333 turns,
  compaction events; stepping `:xhigh` → `:high` **degraded** hard-step
  accuracy — xhigh is genuinely required for its 3B-active reasoning.
- Cache economics: 95.91% build prompt-cache hit rate (88.83% review) —
  prompt-prefix stability is a real cost lever for this model, which is
  exactly what pi-modulator's silent-until-fired + bounded-section design
  protects.

**Workhorses study (Dec 11/21; Qwen4 "the Speed Demon Who Ghosts
Mid-Thought"):**

- Coding 38.1% → 56.0% under the profile; **the only model whose review
  score fell: 50.0% → 46.4%**. Under the profile it found the target
  defect in 6/20 flawed-patch reviews while accepting 7/8 clean ones —
  *"if I only counted how often engineers had to argue with their
  reviewer, Qwen would look terrific."*
- Profile-swap test: models did as well with another model's profile or
  the generic one as with their own (99/105/103 vs 57 vanilla correct
  reviews of 140) — *"what helped them most was the part of the runtime
  they all share."*

Note the tension between the two studies and read it carefully: the
Workhorses Qwen4 *review prose profile* slightly hurt, while era-2's
*structural* v8 calibration (over-pass record + demoted-finding gate)
helped a lot. Stable cross-study signature: **Qwen4 over-approves —
real defects get logged as non-blocking notes and defective diffs get
approved.** Second signature: long deliberation tails → timeouts and
compaction ("ghosts mid-thought").

### 7.3 Factory-local evidence (scanned 2026-12-23)

Throwaway scan of all 217 traces (`/tmp/scan_traces.py`; the real P3
harvest will replace it with ported `habit-guards.mjs` tokenization —
heredoc-body stripping, command classification — instead of regexes):

| role | runs | tool calls | bash share | shell-patch cand. | heredoc uses | serial single-read turns | edit/write failures |
|---|---|---|---|---|---|---|---|
| planner | 43 | 1,971 | 59% | 15 | 29 | 63 | 7 |
| implementer | 71 | 5,326 | 61% | 65 | 105 | 347 | 188 |
| correctness | 35 | 1,684 | 77% | 24 | 33 | 111 | 4 |
| security | 34 | 805 | 72% | 0 | 5 | 32 | 0 |
| maintainability | 34 | 1,260 | 72% | 4 | 21 | 88 | 3 |

- Implementer runs show the DeepSeek-style build habits pi-modulator
  guards target: ~0.9 shell-patch candidates/run, ~4.9 serial
  single-read turns/run, ~2.6 edit/write failures/run. Worst run
  (`task73-implementer-1`): 16 edit failures + 40 serial-read turns.
  Caveat: the regex over-counts (scratch redirects count as patch
  candidates); treat as an upper bound until P3 lands.
- Reviewer runs are bash-heavy inspection (expected, read-only) with
  near-zero edit failures — their failure mode is not tooling habits.
- Outcome corpus (`eval/tranche-20261223T010022Z.jsonl`, 74 task
  records): 34 reached reviewer verdicts, all 34 approved (8A only
  advances on approval); **13 of 34 (38%) carry a subsequent
  outcome-regression** (follow-up commits touching the PR's files), 14
  of 74 overall. Approved-verdict spread: correctness 44,
  maintainability 43, security 14. The 38% is an upper bound (some
  regressions are unrelated later work), but it is the factory's own
  over-approval signal and it points the same way as PathGuided's Qwen4
  bug-recall data.

### 7.4 Plan implications (amendments to §3)

1. **P2 reviewer gates are the highest-value slice — directionally
   evidenced, effect size unestablished (§9.1 downgrade).** PathGuided's
   +14.9 pp bug recall came from exactly the two gates P2 already lists
   (over-pass record, demoted-finding interception), but it is **not
   significant at its own denominators** (10/27 → 14/27: p = 0.27, 95%
   CI on the difference [−11, +41] pp; ~174/arm needed for 80% power),
   and the era it comes from carries PathGuided's disclosed rerun-
   selection bias (§9.2). The factory's own 38% approved+regression
   rate is an uncontrolled upper bound (Wilson CI [24%, 55%]), not a
   commensurate baseline. Recommendation: fund the reviewer gates first
   — expected effect sizes are set by the factory's own A/B (P4), not
   by the era-2 headline; the implementer `checks_run` gate stays
   instrument-only until P3 says otherwise (§5 Q3 recommendation
   unchanged, now with the §9.5 corrections behind it).
2. **P1 seed profile: structural, not model-specific prose.** The
   Workhorses swap test says generic structure ≈ model-specific for
   Qwen4, and era-2's build arm had 0 overrides. So P1 sections carry
   structural contracts (REQ→check mapping, seam-audit lens, evidence
   requirements), and the `calibration` field carries the over-approval
   note — data, not prose modulation. Do not adapt the DeepSeek
   profiles' build rules for Qwen4 on faith.
3. **P3 harvest priority: review-side first.** Verdict-vs-regression
   correlation over the tranche corpus (already computable offline, but
   the revert/follow-up split is free-text today — §9.7); build-side
   habits second (measurable and present in §7.3, but modulation value
   there is unproven for Qwen4 per era-2).
4. **New failure mode to track: deliberation tail.** Qwen4 `:xhigh`
   timeouts, the factory's `budget_exhausted` escalations (tranche
   sample: 541k tokens), and third-party looping reports ("ghosts
   mid-thought") all point at wall-time/token tails. P3 should record
   per-run wall time and token tail alongside the habit signals; tier
   and `--max-time` sizing are modulation-adjacent levers. Do **not**
   lower thinking level as a rescue: era-2 measured `:high` degrading
   Qwen4's hard-step accuracy.
5. **Cache economics support the silent-guards design.** 95.9% cache
   hit means prompt-prefix stability is worth protecting: modulation
   stays bounded appended sections and post-hoc gates, never a rewrite
   of the role-prompt prefix.
6. **Single-model fleet raises the stakes on review gates.** PathGuided's
   split-role pairing advice ("let the cat write, ask the bloodhound to
   check") is not available here without a registry egress change
   (`config/repos.toml` P1.1 note: cross-provider failover needs a human
   egress change first). With every role on Qwen4, the structural review
   gates are the only defect-catch multiplier the fleet has today.

### 7.5 Sources

- `PG-MOD-2026-12-06-QWEN4`, sha256 `81fcf7decf5e` —
  <https://pathguided.com/models/updates/2026-12-06-qwen4-35b-a3b-era2>
- *Meet the Workhorses* (updated Dec 21, 2026) —
  <https://pathguided.com/journal/meet-the-workhorses>
- Workhorses report — <https://pathguided.com/reports/workhorses>
- Factory: `compose.yaml:45-46`; `/mnt/coldStorage/factory-traces`
  (217 traces, 305 MB); `eval/tranche-20261223T010022Z.jsonl`;
  scan script `/tmp/scan_traces.py` (throwaway, deleted after use).
- pi-modulator depth-1 clone, 2026-12-23 (no Qwen references found).

## 8. Addendum 2 — deep research on the plan's shallow spots (2026-12-23)

An audit of the plan as written found six under-researched spots: (1) P5's
premise that omp might not have a hook API; (2) P1's integration point
(never located in code); (3) P2's feasibility (event enum + re-dispatch
precedent never checked); (4) the Qwen4 config mismatch (PathGuided
evaluated `:xhigh` cloud weights; the factory serves 8bit-local); (5) P3's
porting detail (detector internals + `calibration` consumption never
read); (6) cost realism (refusal re-dispatch vs the factory's budget
gates). This addendum records what each turned out to be.

### 8.1 P5's premise was wrong — omp already ships pi-modulator's hook surface

omp (`@oh-my-pi/pi-coding-agent` — the same package family pi-modulator
extends) documents a full extension/hook runtime:

- `tool_call` (pre-execution): return `{ block, reason }` to refuse,
  `input` to replace execution arguments, or `additionalContext` for
  trusted post-result guidance — pi-modulator's `shell_patch_guard`,
  traversal refusal, and overlapping-edit folding are exactly this shape.
- `tool_result` (post-execution): override `content`/`details`/`isError`,
  attach `additionalContext` — the `edit_ergonomics` nudge and
  `missing_path_inventory` shape.
- `pi.setThinkingLevel` / `getThinkingLevel` — pi-modulator's
  `compute_bounds` ceiling mechanism (modulator.ts:373 lowers the level
  in-place; omp exposes the same API).
- `pi.registerTool` — the `modulator_complete_build` /
  `modulator_complete_review` completion-gate tools.
- Lifecycle events: `session_start`, `input`, `before_agent_start`,
  `turn_start`, `turn_end`, `agent_start`, `agent_end`, `context`
  (message-transform), `session_before_compact`, etc.

Mapping gaps (small): Pi's `agent_before_settle` / `agent_settled` /
`model_select` have no documented omp counterparts — `agent_end` is the
nearest, and the settle-style "stopped without calling a completion tool"
interception would need re-targeting. `model_select` is moot for the
factory: the orchestrator resolves the model at spawn from
`[repos.models]`, so profile matching happens *before* launch, not at
runtime — cleaner than pi-modulator's runtime match.

The pin is deliberate, and the repo's own records say so: task-53's plan
("--no-extensions is pinned … Verdict: keep off", about subagent
fan-out), task-57 (denial strategy for context bloat), task-63 ("adds a
*staged* channel without reopening discovery" — the P3.10 `/skills`
precedent). So P5 is not an API question but a pin question: the
established path to any new capability is staged + read-only + pinned
path + discovery off, under 11A/13A review. A staged guard extension
would ride an explicit extension path (ro-mounted, integrity-pinnable)
with ambient discovery staying pinned off; the container sandbox
(egress, mounts, caps) already bounds what it could do.

### 8.2 P1's integration point is concrete (verified in flow.rs)

The spawn message is assembled in two places, both already carrying
additive optional blocks:

- Implementer: `implementer_prompt(&base_prompt, &plan.hash, &plan.body,
  &prompt, &fix_packet, drift_note, skills_block)` (flow.rs:2008-2016).
  The `skills_block` comment states the pattern P1 must follow:
  "missing/malformed ⇒ no block ⇒ byte-identical prompt"
  (flow.rs:2003-2006). `drift_note` is the same shape (advisory, removal
  never changes the drive).
- Planner: `"{role_prompt}\n\n## Task\n\n{prompt}\n\n## Repo\n\n…"`
  (flow.rs:3390-3396).
- Staging precedent: `stage_tool_disclosure` (flow.rs:605-619) reads a
  repo-owned catalog, writes a pinned overlay yml into the per-task
  scratch, returns the block text; absent/empty ⇒ `None` ⇒ launch
  byte-identical to baseline. The `--config` overlay flag rides the same
  atomic pair (lib.rs:268-276).

So P1 = one more additive parameter through these two assembly points +
a staged profile file + SHA pin verification. No new launch machinery, no
argv change in the default (shadow/absent) case.

### 8.3 P2's feasibility: precedent exists; the refusal event is new

Event enum (`crates/factory-core/src/event.rs`): `ChangesRequested` (43),
`AgentRunInterrupted` (93), `AgentRunFailed` (102), `BudgetExhausted`
(106), `Escalated` (109; reasons `LoopCap`/`BudgetCap`/`ResultsGate`/
`SecurityFinding`/`ScopeDriftUnresolved`/`ReviewerDisagreement`),
`OutcomeRegression` (141), `FollowUpProposed` (152). **No
verdict-gate-refusal variant exists** — P2 adds one (e.g.
`VerdictGateRefused`) through the enum, per non-negotiable §2.

Re-dispatch precedents to ride:

1. Reviewer re-dispatch on missing/timeout verdict (8A §1: "a missing
   verdict is not an approval; the reviewer is re-dispatched").
2. CI gate: "Deterministic gate, one fixer batch on red, escalate on
   second red" (flow.rs:2050) — the exact shape of pi-modulator's
   one-refusal budget (`shared_completion_refusals: 1`).
3. Loop caps: `MAX_REVIEW_ROUNDS = 3` (state.rs:30), `MAX_PLAN_CYCLES =
   3` (flow.rs:39).
4. Budget gate → `Escalated{BudgetCap}` (flow.rs:2564-2573: every
   implementer attempt runs behind the dispatch budget gate; CI re-runs
   and PR updates spend budget units, 12A §8/§10).

Gate logic to port, read in full (`src/review-gates.mjs:261-383`,
`evaluateReviewVerdictGates`) — six gate kinds:

| gate | fires on | factory mapping |
|---|---|---|
| `escalate_demoted_finding` | `pass` + non-actionable findings or defect-like limitations | `approve` + any `blocking`/`security`-severity finding present (the factory's severity enum makes this simpler than pi-modulator's regex demotion detection) |
| `triage_blocking_findings` | `needs-fix` + > `max_blocking` (3) actionable findings | `changes` + > N `blocking` findings → demand root-cause merge |
| `verify_runtime_claim` | `needs-fix` + runtime-defect claim + 0 exec commands | `changes` + runtime claim + no verification command in the run trace |
| `require_reachable_witness` | `needs-fix` + edge-case claim without reachable caller | same, witness = `file:line` caller citation |
| `trace_prod_from_test_flaw` | `needs-fix` + evidence-only findings | `changes` + findings citing only test/evidence files |
| `calibration_over_pass_or_reject` | direction from `calibration` | **consumes `calibration.review_dev_record` + `review_tendency` inside the refusal message** — confirms §7.4's "calibration as data" claim mechanistically |

Verdict-vocabulary mapping needed for the port: pi-modulator
`pass`/`needs-fix` + `actionable` flag ↔ factory `approve`/`changes`/
`escalate` + `FactoryFinding.severity`/`class` enums (factory-agent
lib.rs:1019-1075).

### 8.4 Regression evidence refined

`detect_outcome_regression` (factory-github/src/lib.rs:816-860): a
post-merge commit within `outcome_watch_days` (**7** in all three
`repos.toml` repo entries) whose files intersect the PR's files;
classified `revert` (reverts a landed sha) or `follow-up fix`.

Latest tranche (`eval/tranche-20261223T010022Z.jsonl`): 60 regressions =
**60 follow-up fixes, 0 reverts**. So no merged PR has been reverted
inside its 7-day window; 13 of 34 approved tasks (38%, §7.3) carry ≥1
follow-up touching PR files. The metric stays an upper bound (follow-ups
include normal iteration), but revert=0 sharpens the reading: the failure
mode is *ship-then-patch*, consistent with PathGuided's Qwen4
over-approval signature. P3 should join verdicts + findings +
regressions (all present in the laya export) into a per-reviewer
approved-then-patched rate — computable offline today.

### 8.5 Qwen4 config mismatch — measured, plus a data-quality finding

- **The factory does not pin Qwen4's thinking level.** `config.yml`:
  `modelRoles.default: Sushi/Qwen4-35B-A3B-8bit`; `models.yml`:
  `Qwen4-35B-A3B-8bit: reasoning: true, contextWindow: 512000,
  maxTokens: 64000` — no effort/level setting anywhere. PathGuided
  evaluated `:xhigh` and measured `:high` degrading hard-step accuracy;
  the factory's effective effort is omp's unpinned default. Pinning it
  per role is the factory-native `compute_bounds` lever, and it rides the
  existing `--config` overlay staging path (§8.2) — but era-2 says do not
  lower it blindly. First P3 config experiment: pin + measure.
- **Serving differs from the evaluations**: 8bit-quantized local MLX
  (omlx) vs PathGuided's cloud fp8/unknown-quant routes. Their numbers
  are directional for the factory, not exact.
- **Factory trace measurements** (217 traces, rescanned 2026-12-23):
  implementer median 47 turns/run (max 185), thinking_delta median
  4.0 MB/run (max 15.1 MB); task44 needed ≥5 implementer attempts
  (run 1 alone: 163 turns / 190 tool calls / 9.6 MB thinking); the six
  longest-wall traces (task48/49 implementer-5..8, ~289 min) are
  11-turn stalled/interrupted runs, not slow work. The deliberation-tail
  signature is present under the factory's own config; the
  `budget_exhausted` escalations (e.g. 541k tokens) are its factory
  manifestation.
- **Data-quality finding**: trace timestamps are inconsistent — session
  events carry ISO strings, the bulk carry epoch-ms, and many files are
  sparse enough that wall-time stats from traces are unreliable (p50
  artifact ≈ 0 in this scan). The authoritative source is the
  `agent_runs` table: `started_at` / `finished_at` / `duration_secs`
  (factory-store/src/sqlite.rs:99-101, 374-383). **P3 must take wall
  time from the DB, not the traces.**

### 8.6 Cost realism

A P2 refusal costs one re-dispatch run (tokens + wall time) against the
tier budget; the budget gate escalates on exhaustion (`BudgetExhausted`
→ `Escalated{BudgetCap}`), and the M3 incident (2.5M tokens on one Tier 2
before the gate caught it, factory-core/src/repo.rs:141-144) is the
standing argument for keeping refusal budgets at 1 and the instrument
caps tight. The non-token cost is measured: 14/503 (2.8%) of Workhorses
paired runs passed unguided and **failed under guidance** — extra
verification/repair turns break working code (§9.4). PathGuided's
measured price of gates is the refusal + re-run loop itself — the
claimed mechanism behind the +14.9 pp bug recall (§9.1: not significant
at n=27) — so the token cost is real but bounded, and the factory's
38% approved-then-patched rate prices the alternative. The free lever
is config: thinking-level pinning costs nothing but must be measured
before any lowering.

### 8.7 What changes in the plan

1. **P5 premise corrected** (§8.1): the API exists and matches; the
   decision is the pin, via the staged read-only pattern. Rewritten in
   place above; still deferred, still owner-gated.
2. **P1 concretized** (§8.2): exact assembly points (`implementer_prompt`
   flow.rs:2008, planner spawn flow.rs:3390), exact staging precedent
   (`stage_tool_disclosure` flow.rs:605), exact additive-block doctrine
   ("missing ⇒ byte-identical prompt").
3. **P2 specified** (§8.3): one new event variant; four re-dispatch
   precedents to ride; six gates to port with a factory verdict-mapping
   table; `calibration` consumption confirmed in gate logic.
4. **P3 sharpened** (§8.4-8.5): regression metric = per-reviewer
   approved-then-patched rate (0 reverts / 60 follow-ups baseline);
   wall time from `agent_runs`, not traces; first experiment = pin the
   Qwen4 thinking level and measure.
5. **Cost stance** (§8.6): refusal budget 1, instrument caps tight,
   M3 incident as the standing caution.

## 9. Addendum 3 — counter-research review (2026-12-23, external audit + source re-read)

A review of the research claims in §1/§7/§8 against (a) PathGuided's
own primary pages re-read 2026-12-23 (Workhorses report, Spec Gym 2
methodology, PG-MOD-2026-12-06-QWEN4), (b) the tranche export, and
(c) external literature. The plan's in-tree citations were re-verified
and are accurate (`compose.yaml:45-46`; event enum has no
`VerdictGateRefused`; `MAX_REVIEW_ROUNDS=3` state.rs:30,
`MAX_PLAN_CYCLES=3` flow.rs:39; `implementer_prompt` call
flow.rs:~2008, def 3785; `stage_tool_disclosure` flow.rs:605;
`detect_outcome_regression` factory-github/src/lib.rs:816;
`outcome_watch_days=7` ×3 repos.toml). The §7.3 tranche counts
re-derive exactly (74 records; 34 with verdicts; 14 with regressions;
13/34 approved-then-patched; verdict spread 44/43/14; 60 regression
entries, 0 revert-classified). What follows is what the evidence does
**not** support, or contradicts.

### 9.1 The era-2 "+14.9 pp bug recall" headline is not significant at its own denominators

Era-2's own fractions: vanilla 10/27 → v8 14/27. Two-proportion
z = 1.10, p = 0.27; Fisher exact p = 0.41; 95% CI on the difference
≈ [−11 pp, +41 pp]. An 80%-power test of 37%→52% needs ~174 per arm;
era-2 ran 27. §7.4.1's "doubly evidenced" overstates: the factory's
38% is an uncontrolled upper bound (Wilson CI [24%, 55%]) with no
planted-defect denominator and is not commensurate with PathGuided's
recall over 27 planted bugs. Direction is consistent; magnitude is
not established. Same for the Workhorses Qwen4 review *fall*
(14/28 → 13/28, p = 0.79): "the only model whose review score fell"
is also noise — the report itself states no route differs
significantly from Opus.

### 9.2 PathGuided's own disclosures temper the era-2 numbers

- The archived v8-era methodology — the era PG-MOD-2026-12-06-QWEN4
  (§7.2's primary source) belongs to — discloses: *"We saw the scores
  before deciding which reruns to publish. We used 12 of 18 reruns and
  left out six. … This selection favored the enhanced harness."*
- The current (Dec 21) methodology adds: Tier-4 entry required ≥1
  passing Claude Opus 5.5 attempt (reference-model bias); 6 of 7 corpus
  repos are benchmark-author-owned (private, non-rerunnable); *"a
  passing patch can still harbor defects outside test coverage."*
- The plan mixes v8-era numbers (era-2) with Dec-21-protocol numbers
  (Workhorses) without noting the protocol change. Every §7.2
  era-2 citation should carry the rerun-selection caveat.

### 9.3 PathGuided's strongest result undercuts §1's "match the policy to the model" principle

The 420-run profile-swap test (report's own significance analysis):
own-profile 70.7% vs swapped 75.0% vs generic 73.6% vs stock 40.7%.
Own-vs-swapped/generic differences are **not significant**; CIs rule
out an own-profile advantage > +2.1 pp (swapped) / +5.7 pp (generic);
recomputed generic-vs-stock z ≈ 5.6, p < 1e-7 (robust). The generic
profile shipped **zero mid-run rules** — only the Turn-1 env summary,
pre-assembled spec/diff packet, and structured verdict format — and
beat stock by +32.9 pp (CI [17.1, 48.6]). Coding-side fit is an open
question by the report's own admission (20-pair pilot: own 13/20 <
swapped 15/20). Implication: the load-bearing slice is P1's
structural Turn-1 sections + P2's verdict-format/consistency gates,
**not** P3's mid-run detectors or P5. §1's design principle "match the
policy to the active model" should be downgraded from verified to
*contested by the source's own review-side data, untested
build-side*.

### 9.4 Build-side gains are confounded with same-model self-review, and guidance carries measured regression risk

The report's own attribution caveat: 474/586 (80.9%) guided coding
runs included a fresh-session self-review + bounded repair pass **by
the same model** — *"this study measures the combined runtime pipeline
rather than isolating mid-run guards from self-review."* Combined with
era-2's Qwen4 build arm having 0 active overrides, the +17.9 pp Qwen4
build gain is most plausibly the self-review/repair pipeline, not the
guards. Additionally: 14/503 (2.8%) paired runs passed unguided and
**failed under guidance** (extra verification/repair turns break
working code). §8.6's cost realism covers tokens but not this; add
pass→fail reversals to the risk register, and keep P4's
capability-non-regression condition prominent (it already guards this
— say so explicitly).

### 9.5 The `checks_run` gate as specified is gameable, and the repo suite is the wrong bar

- Reward-hacking evidence: BenchJack (arXiv 2605.12673) — evaluators
  trusting test output inside the agent-writable container are
  systematically defeated; Cursor's 2026 audit — 63% of Opus 4.8's
  SWE-bench Pro "resolutions" retrieved the fix rather than derived
  it; DebugML — harness-level cheating across 1,000+ traces;
  "Coding or Cheating?" (arXiv 2611.10404), SpecBench, EvilGenie,
  ImpossibleBench all measure the same propensity. P2's implementer
  gate reads `checks_run` from the verdict JSON — a self-reported
  string the agent writes. As specified ("disjoint from the repo gate
  commands"), listing `make test` without running it passes. Fix:
  cross-check `checks_run` against **executed tool calls in the run
  trace** (P3 telemetry already records them), not the verdict's
  self-report.
- Workhorses audit: 48 of 51 guidance-fixed bugs had **already passed
  the repo's existing test suite**, failing only hidden acceptance
  checks. A gate requiring the repo's declared checks is the wrong bar
  for this failure mode; the junior-protocol analogue (`require_new_
  test_file` + certify matrix rows after the final edit) is what moved
  their numbers. P2 should require diff-covering new/updated tests,
  not just the repo suite.
- Self-correction literature (Huang et al. ICLR 2024; Chen & Shu
  2024; Tyen et al. 2024): models cannot *find* their own errors,
  only correct them when told where. Refusal messages must cite the
  specific locus (pi-modulator's `Missing: {{missing_certification_
  items}}` pattern) or the re-dispatch flails; the refusal budget of
  1 assumes the message is actionable.

### 9.6 Same-model self-review is a documented blind spot the plan does not price in

Implementer and reviewer are the same weights (Qwen4). Self-preference
bias is among the best-replicated results in LLM evaluation:
Panickssery et al. (NeurIPS 2024, evaluators recognize and favor their
own generations); self-preference in rubric-based evaluation (COLM
2026); self-attribution bias (arXiv 2603.04582 — models rate actions
more leniently when framed as their own); "Fresh Eyes Beat a Second
Family" (preregistered cross-family review replay). Consequences for
P2: **consistency gates** (approve + blocking/security finding present
→ refuse; verdict-format gates) survive self-preference — they check
internal inconsistency, not detection. **Detection-dependent gates**
(`verify_runtime_claim`, `require_reachable_witness`) require the
reviewer to *find* a defect in its own model's output — exactly where
self-preference bites. And the 38% approved-then-patched rate is
confounded: part may be a same-family review artifact, not a "Qwen4
tendency". §7.4.6 understates this — the unavailable split-role
pairing is precisely what the detection gates lean on. Until an egress
change allows a cross-family reviewer arm, treat detection-gate gains
as an upper bound; P4 should include that arm if ever permitted.

### 9.7 Tranche nuances the §7.3 wording hides

"34 reached reviewer verdicts, all 34 approved" is true at task level
(all advanced), but the export carries **146 verdicts / 34 tasks**:
only 10 tasks were unanimous; 45 verdicts were non-approving and
coexisted with advance. The state machine gates on `blocking == 0`
(state.rs:263), not unanimous approval — advisory dissent does not
block. Two consequences: (a) P2's demotion gate targets a real seam
(blocking→limitation demotion is exactly how `blocking == 0` gets
faked) — this strengthens the plan's gate #1; (b) P3 must split
first-pass approvals from post-dissent-round approvals — the
modulation question differs in each. Also §8.4's "60 follow-up fixes,
0 reverts": the tranche export carries no structured
revert/follow-up field — the classification lives only in free-text
`summary` strings (re-verified: 0 summaries match /revert/i). P3
should demand a structured classification in the laya export before
building the metric on it.

### 9.8 External support worth adding to §1

- Microsoft Freehand (Zeng et al., arXiv 2612.02442, cited in the
  Workhorses report): replacing heavy harnesses with a bare shell
  raised frontier scores (+5.1 avg, Terminal-Bench 4) but lowered
  small models (−5.1 to −6.7; DeepSeek V4.1 Flash 28.9→23.8).
  Scaffolding value is **model-size-conditional**: it supports the
  plan's direction for Qwen4-35B-A3B but is not a universal
  principle — §1 should state the conditionality.
- Adoption pressure on pi-modulator is real but unvalidated:
  hermes-agent catalog PR (NousResearch/hermes-agent#175065) and
  pandacode issue (aicodeking/pandacode#755) request the technology;
  **no third-party replication of the numbers exists** as of
  2026-12-23. All effect sizes remain the vendor's own.

### 9.9 Net effect on the plan

1. §7.4.1 "doubly evidenced" → **downgrade**: directionally
   consistent, individually non-significant. P2 reviewer gates remain
   the highest-value slice, but expected effect sizes must be set by
   the factory's own A/B (P4), not by the era-2 headline.
2. §1 "match the policy to the model" → **contested** (review side:
   own ≤ generic, NS; build side: open per the source). P1 sections
   stay structural (§7.4.2's conclusion survives; the principle's
   framing does not).
3. P2 implementer gate: `checks_run` must be verified against
   **executed tool calls in the trace**, and the bar must be
   diff-covering new tests, not the repo suite (§9.5) — as specified
   it is gameable and targets the wrong failure mode.
4. Risk register: add the 2.8% pass→fail reversal (§9.4) alongside
   token cost; keep P4's capability-non-regression condition
   prominent.
5. P3 additions: split first-pass vs post-dissent approvals;
   join verdicts against traces; the revert/follow-up classification
   is free-text today (§9.7).
6. **The single strongest lever in all of PathGuided's data is the
   generic structural Turn-1 packet** (zero mid-run rules, +32.9 pp,
   robust). If the owner funds one phase only: P1 structural sections
   + P2 verdict-format/consistency gates. P3's habit detectors and P5
   are the least-evidenced parts of the plan.

_Applied to the plan body in place on 2026-12-23 (§1, §3 P2/P3/P4, §5
Q1, §6, §7.4, §8.6); §9 is retained as the review record._