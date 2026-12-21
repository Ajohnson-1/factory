# Error analysis — the standing quarterly routine

Closes gap G4 (`research/ai-evals-course-gap-report-2026-12-14.md` §G4, P1):
error analysis was anecdotal — no trace-coding routine, no failure-mode
counts, no frequency×harm ranking. This doc is the standing procedure;
`scripts/error_analysis.py` is its tooling; `scripts/test_error_analysis.py`
pins the tooling's contract (plain `python3`, stdlib only).

The routine is the course's qualitative-research spine applied to factory
traces (M2 of the evals course): **open coding → axial coding** over a
sample of exported tasks, **~100 traces** as the scale floor, a
**frequency×harm ranking** to drive fix priority, and **inter-rater
agreement (κ > 0.6 acceptable, > 0.8 good)** once a second coder exists.
Every fixed failure's trace must end up addable to `eval/cases.jsonl` as a
regression case, so the weekly drift scan (`make eval`, compose
`factory-eval`) scores it forever.

## When

- Quarterly, alongside the regulator review (`docs/ops-quarterly.md`
  → `## Error analysis`).
- Also after any **incident cluster** (three or more tasks escalating with
  the same packet reason inside a week): sample the cluster immediately,
  do not wait for the quarter.

## Inputs

```bash
make cli ARGS='export laya --out eval/laya-<date>.jsonl'   # fresh export
```

Committed exports (`eval/laya-*.jsonl`) are the population; the record key
is `(export stem, task_id)` — task ids collide across exports, the stem
disambiguates. **Trace bodies are host-only** (12A §2): exports ship
`runs[].trace_path` references, never bodies. Opening a trace is an
inherently human, on-host step for flagged records — the tool never fakes
it (see *What still needs human coders*).

## Sampling

```bash
python3 scripts/error_analysis.py sample --files 'eval/laya-*.jsonl' \
    --n 100 --seed 0 --out eval/coding-sample.txt
```

Deterministic: same seed + same files → identical sample (pinned by test).
`--n` is the course's ~100-trace floor; a population smaller than `n`
samples the whole population — the honest first tranche. Rotate the seed
(and the export set) each quarter so tranches sample the newest tasks.

## The three-pass coding procedure

### Pass 1 — machine coding

```bash
python3 scripts/error_analysis.py code --sample eval/coding-sample.txt \
    --out eval/coding-2027Q1-tranche-01.jsonl
# or code every record of given exports:
python3 scripts/error_analysis.py code eval/laya-2027-01-01.jsonl \
    --out eval/coding-2027Q1-tranche-01.jsonl
```

Codes each record into a tranche JSONL (one line per record):

```json
{"export": "laya-x", "task_id": 7, "repo": "...", "state": "Merged",
 "machine": {"codes": [...], "counts": {...}, "harm": 3, "evidence": [...]},
 "human": {"codes": [], "harm_override": null, "notes": "", "coder": ""},
 "open_signals": ["..."], "resolution": null}
```

Machine code forms (the taxonomies, never force-mapped):

| code | source | vocabulary |
|---|---|---|
| `event:escalated:<reason>` | `escalated` event payloads | frozen `EscalationReason` enum, wire name verbatim |
| `packet:<reason>` | `escalations[]` rows | orchestrator free-form stable strings |
| `failure:<kind>` | `agent_run_failed` events | frozen `FailureKind` enum, verbatim |
| `13A:<n>` | mechanically detectable 13A §7 rows | spec table row numbers |
| `outcome:regression` | `outcome_regressions[]` / `OutcomeRegression` events, deduped by `observed_sha` | (a packet row with reason `outcome_regression` is noted, not double-counted) |
| `signal:<name>` | unreconciled failure evidence | open-coding worklist |

Two escalation vocabularies are distinct and both coded: the **enum**
(`EscalationReason` in `crates/factory-core/src/event.rs`, frozen) appears
in `escalated` *events*; the **packet** strings (`budget_cap`,
`security_finding`, `factory_merge_guard`, `pr_closed`, `infra_fault`,
`outcome_regression`, `regulator_fault`, `overhead_alert`) are written by
the orchestrator into the `escalations` *table*. Four packet reasons have
**no enum variant** (factory-core is frozen — the worker.rs comments say
so explicitly); they keep their packet codes forever. Where a packet
reason does have a variant, the crosswalk lives in `PACKET_TO_ENUM`
(`budget_cap`→BudgetCap, `security_finding`→SecurityFinding,
`infra_fault`→InfraFault, `pr_closed`→PrClosedUnmerged). A drift-guard
test parses `event.rs` and fails if the script's constants move.

Signals (also listed in the record's `open_signals`): interrupted-run
streaks without an `infra_fault` packet (Interrupted is **not** a failure,
12A), `ci_completed` with `green:false` (red CI → fix loop, not
escalation), `lease_expired` churn (≥2), `agent_run_failed` with
unknown/missing kind, unknown escalation reason strings,
`plan_rejected`/`changes_requested` counts.

Re-running `code` regenerates the `machine` section and **preserves** the
`human` sections (merge by record key) — the tool never overwrites human
content (pinned by test).

### Pass 2 — human open coding

For every record with `open_signals` (the report's worklist appendix):

1. Assign or map a code in `human.codes`; record `human.coder`.
2. Override `machine.harm` via `human.harm_override` **with a rationale
   in `human.notes`** where the machine default misreads context (the
   machine rubric is a default, not a verdict).
3. For flagged/ambiguous records, open the trace body **on the host**
   (`runs[].trace_path` under `/home/factory/factory-traces/`) — the
   course's scoped-evidence step. Exports never carry bodies (12A §2), so
   this step cannot be automated and is never claimed by the tool.
4. New fault classes noticed while coding go into `human.notes` — they are
   the raw material for pass 3.

### Pass 3 — axial coding

Cluster the open codes: which notes describe the same underlying fault
(e.g. "budget burned on a docs task" + "fix loop never lands green" +
"agent failure ×4 on a one-line change" → one cluster: *under-scoped task
data*). Promoting a new code into the taxonomy is a **spec change PR** —
`docs/specs/**` is protected (13A §6), so promotion is human-only, never
a tool or agent act.

## Taxonomy crosswalk

### Escalation vocabularies

| evidence | vocabulary | coded as | enum variant |
|---|---|---|---|
| `escalated` event | `EscalationReason` (frozen) | `event:escalated:<wire>` | — (verbatim) |
| packet `budget_cap` | orchestrator string | `packet:budget_cap` | BudgetCap |
| packet `security_finding` | orchestrator string | `packet:security_finding` | SecurityFinding |
| packet `infra_fault` | orchestrator string | `packet:infra_fault` | InfraFault |
| packet `pr_closed` | orchestrator string | `packet:pr_closed` | PrClosedUnmerged |
| packet `factory_merge_guard` | orchestrator string | `packet:factory_merge_guard` | **none — never mapped** |
| packet `outcome_regression` | orchestrator string | `packet:outcome_regression` | **none — never mapped** |
| packet `regulator_fault` | orchestrator string | `packet:regulator_fault` | **none — never mapped** |
| packet `overhead_alert` | orchestrator string | `packet:overhead_alert` | **none — never mapped** |
| `agent_run_failed.kind` | `FailureKind` (frozen) | `failure:<kind>` | — (verbatim) |
| outcome regression | events + `outcome_regressions[]` | `outcome:regression` | — |

### 13A §7 failure-mode rows (docs/specs/13A-self-modification.md)

| row | fault | mechanical detection from exports | code | human-only |
|---|---|---|---|---|
| 1 | task edits protected path, undeclared | `protected_paths_undeclared` event | `13A:1` | no |
| 2 | task edits protected path, declared | — | — | **yes** (PR diff) |
| 3 | task rewrites `check_pr_policy.py`/workflow | — | — | **yes** (PR diff) |
| 4 | task relaxes `protected_paths` | — | — | **yes** (PR diff) |
| 5 | task ships an oscillating gate | — | — | **yes** (host/regression test) |
| 6 | infra dies (docker/DNS/git) | `infra_fault` packet or interrupted-run streak | `packet:infra_fault`, `13A:6` | no |
| 7 | corrupt projection after bad self-mod merge | `regulator_fault` packet | `packet:regulator_fault`, `13A:7` | no |
| 8 | human merges factory PR | `factory_merge_guard` packet | `packet:factory_merge_guard`, `13A:8` | no |
| 9 | daemon crash mid-drive | — | — | **yes** (host logs) |

## Harm rubric

Machine default per record; a human `harm_override` always wins. Priority
H3 > H2 > H1 > H0.

| harm | meaning | trigger |
|---|---|---|
| H3 | outcome harm | `outcome:regression` or `packet:factory_merge_guard` (merged-then-regressed / boundary breach) |
| H2 | escalation harm | any escalation code (`event:escalated:*` / `packet:*`) — the task parked for a human |
| H1 | recoverable failure | any `failure:*`, `13A:*`, `signal:*` code |
| H0 | no failure signal | none of the above |

## Report reading and prioritization

```bash
python3 scripts/error_analysis.py report --tranche eval/coding-2027Q1-tranche-01.jsonl
```

Frequency×harm table (TSV to stdout and
`eval/error-analysis-report-<utcstamp>.tsv`): per code — `occurrences`
(underlying packet rows/events), `records` (distinct tasks), `mean_harm`,
`sum_harm`, **`rank = occurrences × mean_harm`**, record ids; plus an
open-signals appendix (the human-coder worklist, human notes included).

The ranking drives what gets fixed first, and the intervention order is
the course plan's M7: **data → prompt → tools → model → settings** — fix
the top-ranked failure mode at the cheapest intervention layer that
explains it. A top-rank `packet:budget_cap` cluster is a *task-data/prompt*
problem (under-scoped tasks burning tokens), not a model problem; retune
the model only after the data and prompt layers are exhausted. (The
cybernetic plan's §7 leverage ordering agrees: budget-cap numbers are the
lowest lever.)

## The fixed-failure rule

`resolution: "fixed"` is **operator knowledge** — nothing in an export
says "fixed". When a failure mode's fix is confirmed:

1. Mark the tranche record `"resolution": "fixed"`.
2. `python3 scripts/error_analysis.py add-cases --tranche <tranche> --dry-run`
   and review the emitted case.
3. `python3 scripts/error_analysis.py add-cases --tranche <tranche> --append eval/cases.jsonl`
   (dedups on existing case ids).
4. The weekly scan scores it: the emitted case carries its own
   `expected_band`, so `run_eval.py` scores it as-is — **`run_eval.py` is
   deliberately untouched** (a case with a band is never SKIP).

Emitted case shape: `id = trace-<task_id>-<export-stem>`,
`source: "trace-coding"`, provenance fields (`task_id`, `export`, `codes`),
`kind = TRACE:<PRIMARY>` (primary = the highest-harm code, ties
alphabetical), `title` = repo + truncated first prompt line, `verdictText`
= the record's escalation/outcome-regression summary verbatim (exports are
redacted at export time) or a deterministic digest (state, codes, run
statuses, CI results, drift paths) when no packet exists.

**Band calibration (dated note discipline).** `TRACE_BANDS` in
`error_analysis.py` is frozen: `outcome:regression`→high, escalations→high,
`infra_fault`→mid, red-CI/scope-drift→mid, default mid. The first-tranche
verification of these bands against the live OpenJev judge is an operator
step (`make eval`, cases mode) — record the measured scores and any retune
**here with a date**, exactly like the 2026-12-08 `KIND_EXPECT` calibration
in `run_eval.py` (retuning is deliberate, never silent).

> Band calibration: **pending** — no `TRACE:*` case has been scored by the
> live judge yet (none is appended until an operator confirms a fixed
> failure). First verification due with the first `add-cases` run.

## Artifact naming

| artifact | name |
|---|---|
| tranche | `eval/coding-<quarter>-tranche-NN.jsonl` (NN = next free) |
| report | `eval/error-analysis-report-<utcstamp>.tsv` |
| emitted case ids | `trace-<task_id>-<export-stem>` |

## What still needs human coders

1. **Scale to the ~100-trace floor**: the committed tranche has 10 records;
   reaching the course's ~100 needs ~90 more task exports from the live
   store (`factory export laya`) — quarterly tranches sample the newest
   exports.
2. **Open-coding pass**: every record with `open_signals` needs a
   human/LLM coder to assign or map codes; promoting a new code into the
   taxonomy is a spec change (`docs/specs/**` protected — human-only,
   13A §6).
3. **13A rows 2-5, 9**: declared-protected edits, policy-script/workflow
   rewrites, `protected_paths` relaxation, oscillating gate, daemon crash —
   PR-diff inspection or host logs, not task exports.
4. **Trace-body review**: bodies are host-only (12A §2); a human opens
   `runs[].trace_path` for flagged/ambiguous records.
5. **Harm adjudication** where the machine default misreads context
   (override + rationale in the tranche).
6. **Band calibration** for `TRACE:*` case kinds: first-tranche
   verification against the live OpenJev judge, dated note (above).
7. **Inter-rater agreement**: one coder → no κ yet; at ≥20 records,
   double-code ~20% for κ (course bar > 0.6 / > 0.8) — requires a second
   coder.
8. **Fixed-failure confirmation**: `resolution: "fixed"` is operator
   knowledge, never in the export.

## First coded tranche — 2026Q4-01

`eval/coding-2026Q4-tranche-01.jsonl`: the whole committed
`eval/laya-x.jsonl` population (10 records — the "laya-x.jsonl-scale"
start), machine pass + implementer-as-first-coder human pass
(`coder: "machine+llm-pass"`), report
`eval/error-analysis-report-20261216T014730Z.tsv`.

- Machine tallies (reconcile against the export): 42 escalation packet
  rows (`budget_cap`×39, `security_finding`×2, `outcome_regression`×1);
  2 `escalated` events (security_finding×2); 13 `agent_run_failed`
  (agent×6, ci×4, infrastructure×3); 1 `outcome_regression` event (task 7,
  Merged); states Merged×4, Escalated×3, Received/AwaitingMerge/Planning×1.
- Harm spread: H3×1 (task 7 — the post-merge outcome regression, the
  tranche's only ground-truth regression label and the first
  `add-cases` candidate once an operator confirms a fix), H2×6, H1×1, H0×2.
- Top of the frequency×harm table: `packet:budget_cap` — occurrences 39 ×
  mean_harm 2.00 = **rank 78.0**, far ahead of `failure:agent` (14.0).
  The M7 reading: budget exhaustion dominates and the worst offender
  (task 10) is a *README task in the factory repo that burned 1.19M tokens*
  — a task-data/prompt problem, not a model problem. Carried as the first
  prioritization item.
- κ: not computed — one coder (the implementer, as first coder). A second
  coder is required per *what still needs human coders* #7.