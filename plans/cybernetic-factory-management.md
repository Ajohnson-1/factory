# Cybernetic Management of the Software Factory

Applies `research/cybernetic-management/` (from the Timberborn video's topic
list) to running this repo's factory: an event-sourced orchestrator that turns
prompts into reviewed, CI-green PRs by running omp agents in disposable
containers. Status baseline: M1–M3 exits met (see `RewritePlan.md` §6); M4
(sandbox enforcement + takeover), M5 (self-modification, Laya scoring), M6
(vault) ahead.

Cited research: `research/cybernetic-management/0N-*.md` below as [R1]–[R9];
the video transcript itself is archived at `research/cybernetic-management/transcript.md`.

## 1. The factory as a cybernetic system

The factory is a regulator in the exact sense of [R1]: sensor → comparator →
actuator around a controlled variable. Its essential variable is *the flow of
prompts into merged, verified PRs within policy*. The plant is the delivery
pipeline (plan → implement → CI → review → merge); the disturbances are task
variety, repo/toolchain drift, agent behavior variance, crash/failure, and
GitHub/CI availability.

The design already gets the cybernetics right in several places — these are
the parts to preserve under any future "efficiency" refactor:

| Mechanism | Cybernetic function |
| --- | --- |
| Append-only `task_events` + pure `apply` | The sensor is the ground truth; state is a projection, never a second source. A lying sensor caused three of the M3 defects (`merged` derived from `merged_at`; the `false`-seeded status fold) — [R1]'s "sensor lying" failure class, caught by replay-vs-projection ANOMALY checks. |
| Round = frozen head SHA | Eliminates sensor error from a moving target; the comparator always evaluates one exact state. |
| Bounded loops (CI fix ≤5, review rounds ≤3) | Loop gain control; bounded retry = balancing loop that degrades to escalation instead of oscillating forever [R1]. |
| `merge_ready` as a single predicate re-evaluated per event | The comparator: goal, sensor reading, and decision in one deterministic place. |
| Escalation packets (`BUDGET_EXHAUSTED`, security finding) | The variety spillway: when the automated regulator's variety is exhausted, load transfers to the higher-variety regulator (human) with full context [R2]. |
| `SCOPE_DRIFT_DETECTED` → re-approval | Feedforward plan + feedback diff: the plan attenuates expected variety, the diff catches unmodeled variety [R1]. |

### 1.1 Control-loop inventory (fill in the four parts explicitly)

Per [R1], structural weakness = a loop missing a part. Current loops:

| Loop | Goal | Sensor | Comparator/actuator | Delay | Status |
| --- | --- | --- | --- | --- | --- |
| CI fix | checks green on head | Actions API poll | fix batch / rerun (≤5) | CI runtime + poll interval | OK |
| Review | required reviewers approve head | reviewer runs on frozen SHA | fix batch (≤3) | reviewer latency | OK |
| Budget | spend ≤ tier cap | usage accounting | park + packet | one drive | OK, but see §4 |
| Liveness | no orphaned runs | lease heartbeat | lease expiry → resume | heartbeat period | OK |
| Merge observation | closed state matches GitHub | PR-list poll | closeout events | poll interval | OK |
| **Post-merge outcome** | merged PRs stay good | **none** | none | — | **MISSING** |
| **Plan quality** | plans predict reality | implicit (scope drift events) | re-approval only | per task | sensor exists, unaggregated |
| **Regulator health** | orchestrator itself sane | ANOMALY (replay≠projection) | ? (manual) | — | sensor, no actuator |

Actions:
- **A1. Add the post-merge feedback loop.** Sensor: within N days of MERGED,
  watch the same repo/paths for reverts, follow-up fix commits, or CI
  regressions touching the PR's files; emit `OUTCOME_REGRESSION`. Without it
  the factory optimizes "merged", not "good" — Meadows' missing-feedback
  pattern ([R4]: the most common malfunction cause, cheapest fix: just route
  the information to the decision point). Feed it into Laya (M5) as the label
  closest to the true goal.
- **A2. Aggregate scope drift into a plan-quality signal.** `scope_drift`
  events are already the sensor; compute drift rate per repo/tier weekly and
  show it in `factory status` (front-hall meter effect, [R4]). If drift rate
  rises, the planner prompt/tiering is the lever, not more re-approvals.
- **A3. Give the regulator-health loop an actuator.** ANOMALY currently means
  a human finds out eventually; make it park the daemon's scheduling (stop
  claiming tasks) — visibility without corrective power is not a loop ([R1]).

## 2. Requisite variety: budget the escalation channel

[R2]: fail either by attenuating signals or by central overload. The factory's
center is the human (approvals, escalations, merges — branch protection makes
humans the merge actuator by design).

Concrete variety policy:

- **Do the variety count, quarterly** ([R2], video ch. 11 arithmetic): list
  the task-disturbance classes actually observed in the event log (crash,
  lease loss, CI red, scope drift, security trigger, API-shape change, …)
  and the counteraction classes the daemon actually has (fix batch, rerun,
  re-plan, park, escalate-packet, resume, takeover). If classes observed >
  counteraction classes, the residual is *mathematically* unmanaged — the
  response is a new counteraction class or new attenuation, not a harder-
  working human. Target the 15-vs-10 posture ([R2]): counteraction classes
  above observed classes = structural slack, same argument as §6's idle slot.
- **The escalation channel is an algedonic channel** ([R3]): a bypass route
  for tolerance breaches over ordinary reporting. `BUDGET_EXHAUSTED`,
  `security_escalations`, and ANOMALY already bypass the fix-loop reporting
  straight to the human — audit quarterly that every essential variable
  (merged-with-good-outcome, budget, policy, liveness) has a live bypass
  path; a tolerance without an algedonic route is the video's "missing
  forest for the dashboard" in embryo.
- **Feedback ≠ command** ([R3]) is already law here: reviewer verdicts are
  measurements; only `merge_ready` commands ([R3] formalizes what
  `AGENTS.md` #4 mandates). The second half of the rule — *audit each
  response for unexpected consequences* — is what the next review round
  does; keep fix batches out of "silent success": every response shows up as
  a new frozen SHA that re-enters sensing.
- **Bad-tide test (A7)** ([R2], requisite complexity): the collapse mode is
  misclassifying a *novel* disturbance as a familiar one (toxic tide stored
  as drought). Seed adversarial eval cases the current taxonomy has no
  bucket for — prompt-injection-shaped text in repo/PR content, tests that
  pass but assert nothing, a plan whose scope is "correct" but semantically
  wrong. Every case that flows through misclassified adds one counteraction
  class. Note M3's credential-literal finding is this test having passed
  once (novel trigger → correct algedonic escalation, not silent fix).
- **Escalation rate is the variety-overflow sensor.** Track events/human
  interventions per merged PR (`factory status`). If a human touches more than
  a target fraction of tasks end-to-end, the response is **not** working the
  human harder — it is adding counteraction classes (new automatic fix
  categories, new tiers, new policy predicates) or better attenuation
  (tighter triage), per [R2]'s variety-engineering rule. The M2 lesson —
  budget caps retuned after the first real crash — is the same law via a late
  sensor: caps (regulator variety) were set below observed disturbance
  variety.
- **Tiering is the attenuation stage.** Keep tiers as meaningful variety
  classes (which reviewers, which budgets, which approvals), and audit
  quarterly that tier assignment still discriminates: if 90% of tasks are one
  tier, the classifier is attenuating everything into noise ([R2] failure
  mode 1).
- **M4's takeover must be a real second regulator, not advisory.** IIASA's
  anti-pseudo-control finding ([R2]): control belongs where intervention
  happens. `factory takeover` should give the human the same actuator surface
  the daemon has (dispatch, verify, merge-prep), not just visibility.
- **Every new counteraction is itself a disturbance** (Poulis & Poulis,
  [R2]): each new automatic behavior (e.g., auto-rebase, auto-approval tiers)
  needs its own bound, sensor, and escalation path at introduction, or it
  becomes the next unmodeled failure sequence.

## 3. VSM map: check every function exists at every recursion level

[R3] as diagnostic, not doctrine. The factory's S1 (value-producing units) is
the per-task implementer container; everything else in the daemon is S2/S3/S4/S5 for the factory-as-organization, and the whole factory is itself an S1 unit inside the human's organization — recursion applies at both levels.

| VSM function | Factory counterpart | Health check |
| --- | --- | --- |
| S1 operations | implementer container + worktree (the only value producers) | don't let verification machinery be counted as production |
| S2 coordination | concurrency caps, worktree scheduling, dedupe keys, per-repo registry, review-guide standards | S2 must not command: scheduling/dedupe decide *when/where*, never *what*; the global-UNIQUE `dedup_key` collision (fixed by task-id scoping) was S2 machinery generating S3-level incidents |
| S3 control | orchestrator worker: leases, budgets, dispatch | inside-and-now; keep it from colonizing S4 (below) |
| **S3\* audit** | replay-vs-projection ANOMALY; **A4: randomized post-merge spot audit** — every k-th merged PR gets a fresh reviewer (model or human) dispatched from a path the pipeline can't see coming, bypassing the round machinery | [R3]: without S3\*, the center knows only what S1 reports; make it informational, not punitive, or the channel lies |
| S4 intelligence | eval golden tasks, repo onboarding scans, CI/Actions API shape drift (the Checks-API denial was an environment surprise absorbed ad hoc) | **A5: give S4 standing capacity**: run `eval/cases.jsonl` against the current toolchain/images on a schedule, and watch upstream (omp releases, runner base images, GitHub API changes). Today's-numbers pressure means S4 happens only when an incident forces it — the classic S3 colonization ([R3]) |
| S5 policy | `AGENTS.md` non-negotiables + `RewritePlan.md` decision record + the human | identity work lives here: new states/paths/tiers are S5 decisions (event enum changes), not S3 tuning |

Missing-level diagnosis to run now (A6): the *task* recursion level has S1
(implementer) but no S2/S3 — deliberately; an agent has no internal
coordination of subunits. That's coherent *until* agents run subagents
(task/eval tooling); if implementer agents fan out, task-level budget/lease
semantics must recurse too (per-run budgets inside one task).

## 4. Metrics: design against Goodhart before the dashboard exists

[R5] + [R6]. The factory's participants (agents) read their evaluation
criteria — prompts, review contracts, tier caps are visible contracts — so
Campbell-style gaming operates with per-run latency, and PR-Agent/reviewer
signals are performance-able.

Metric policy for M5's Laya scoring and day-to-day KPIs:

- **M1. The primary metric is outcome-shaped, not output-shaped**: v0 §14's
  human-minutes-per-merged-PR plus A1's regression rate. PR count, tokens,
  and rounds are process signals, never targets — conditioning merges on
  "low tokens" selects the regression-to-target failure ([R5] mode 1: the
  cheapest merges are the least-tested ones).
- **M2. Budgets are satisficing caps, and watch Shorrock's law** ([R5]): a
  token cap on an efficiency metric becomes a target — implementers will trim
  tests/docs to land under it. Mitigation: the cap plus A1 regression sensing
  plus diversified required signals (correctness + security + CI, already
  multi-metric by design — keep reviewers' *criteria* partially private via
  review-guide rotation, i.e., secret-metric and randomization levers from
  [R5]: randomized reviewer sampling and periodic unpublished judge metrics
  make gaming unprofitable).
- **M3. Post-hoc judging is the strongest anti-gaming lever available**
  ([R5]): Laya's LLM-judge at M5 should score some tasks on criteria chosen
  *after* the run completes (weights selected post-hoc from the outcome data),
  and PR-Agent's advisory pass is already a soft metric — keep it never-gating
  ([R6]: opacity + accountability gap is what makes algorithmic management
  toxic for humans; agents don't suffer unfairness, but the *operator* must
  never be fooled by the score).
- **M4. Monitor incentivized behaviors, not just outcomes** ([R5]): add a
  weekly second-order check for gaming signatures — test-count deltas vs.
  scope, review-round counts that collapse abruptly, plan scope shrinkage.
  These are the "repeat sales" signals for merge-rate KPIs.
- **M5. Dashboard rule: no number without an actuator within reach** ([R1],
  [R4]). Every metric shown in `factory status` must sit next to the command
  that responds to it (`escalate`, `ack`, `stop`, `takeover`, approve). A
  metric with no command is decoration; drop it or build the command.
- **M6. Own the second-order position** ([R9]): the operator chose which
  events exist, what counts as a signal, and what the dashboard filters out
  — green status does not mean no problem, it means no problem *in the
  taxonomy you designed* (the carrot-yield death). Two standing defenses:
  (a) a quarterly **boundary review** — list what current metrics filter out
  (quality beyond tests, drift in agent behavior, prompt-quality decay) and
  pick one to un-filter; (b) von Foerster's imperative as the S5 test for
  every new policy: *always act to increase the number of choices* — a new
  rule that removes counteraction classes (fewer paths, narrower tiers,
  fewer commands) is a variety cut and must be justified against the §2
  variety count, not against convenience. The label effect is live here too:
  tier assignment and prompt framing shape agent behavior, so review whether
  tasks labeled low-tier get self-fulfilling thin plans.

## 5. Algorithmic management: the factory manages agents, and manages you

[R6]; video ch. 5: algorithmic management = the cybernetic feedback loops
plus **continuous black-box optimization of the variables themselves over
massive data streams** — which is exactly what Laya scoring + prompt/tier
auto-tuning would make of this factory, and why [R6]'s opacity, gaming, and
contestation findings are the forward risk for M5, not just background.
The factory *is* algorithmic management: task allocation (orchestrator),
monitoring (event log, usage, traces), evaluation (reviewers, Laya),
discipline (budget park, rejection, escalation) — the OECD/JRC definition
verbatim with AI workers. Two consequences:

- **Design the managed-worker contract well.** Agents get: visible rules
  (prompts, AGENTS/floorplan constraints — direction is transparent), opaque
  evaluation details (per M2's review-guide rotation and M3's post-hoc judge —
  evaluation is partially secret), and a real appeal channel: findings →
  `ack`/`escalate` is the discipline-appeal surface. Keep it complete; the
  literature's failure cases are all allocation+scoring *without* appeal.
- **Watch the operator side.** [R6]'s "dashboards become the boss": the
  human in this design must stay S5/S3\* (identity, audit, exception
  handling), not sink into S3 queue-clearing (approving every plan without
  reading it is pseudo-decision). Human-minutes-per-PR (already computed) is
  also the sensor for *the human being managed by their own dashboard* — if
  approval minutes dominate the human budget, raise tier thresholds (let
  lower-variety tasks self-approve under policy) rather than approving faster.

## 6. Efficiency vs. collapse: coupling analysis and slack

[R7], with the Timberborn spillway intuition [R8]. The factory's chains and
their coupling:

```
prompt → daemon(claims) → docker(sibling) → omp run → git push → GitHub → Actions CI → reviewers → merge_ready → human merge
```

Already decoupled (keep):

- Lease/heartbeat + re-dispatch: daemon↔work is loosely coupled; `docker rm
  -f` mid-run resumes cleanly (M2 exit). This is the queue-buffer pattern
  [R7] prescribes; don't "optimize" it away into synchronous handoffs.
- Reserved cleanup budget: a money/token buffer at the regulator's failure
  boundary — exactly the lake-instead-of-river buffer ([R4] #11). Keep it
  sized above worst-case escalation cost, not at zero "unused".

Collapse risks to manage at M4–M5:

- **C1. Temporal compression on the human path.** Human merge + approvals are
  the tightest coupling (temporal compression, [R7]). With one human,
  availability is the single point: keep pause/queue states (parked tasks are
  async buffers), and make sure nothing *propagates* while a human is away —
  a parked fleet must be safe indefinitely, which is what leases already
  provide; extend that guarantee to token lifetime (short-lived tokens minted
  per dispatch, not held across human-latency waits — check the M4 token-file
  design against long approval waits).
- **C2. Shared-infrastructure coupling.** Docker daemon, GitHub API, and the
  SQLite volume are single points whose failure couples every task. Defense =
  complexity budget ([R7]): M4/M5 features (self-modification, deploy
  ownership, Laya) each add an accident sequence; sequence them (RewritePlan
  already does) and fault-inject each: daemon container killed, GitHub API
  5xx, Actions API shape change, SQLite lock. M2/M4 already do the first;
  make API-shape drift an eval fixture (A5).
- **C3. Dormant mechanisms must be exercised, not just present** ([R4] #8,
  [R7] HRT). `takeover`, `ack`, `escalate`, forced stop, and the reserved
  budget look unused at steady state — the efficiency temptation will cut
  their surface. Make each one a scheduled drill: e.g., every ≥10th task,
  exercise `takeover` end-to-end in a sandbox repo, or the emergency loop
  fails exactly when needed.
- **C4. Regulation-cost exhaustion** ([R2] via Boisot & McKelvey): when
  sensing/deciding/responding costs more than the core operation produces,
  the system starves rather than being attacked (Timberborn: harvest
  carrots, never build pumps, die of thirst — but symmetrically: pumps that
  eat every calorie also kill the colony). Live evidence: M3's exit run
  burned 2.5M tokens across 4 implementer runs, 3 fix batches, and 2
  reviewer rounds before budget-gating a Tier-2 task. Add **A8: a
  verification-overhead ratio** — tokens/human-minutes spent on review, CI,
  and re-planning vs. implementation, per tier — as an essential variable
  with its own algedonic threshold. Regulation must stay affordable per tier
  *by design*, not discovered at budget-exhaustion.
- **C5. Utilization pressure = coupling through time.** Don't run concurrent
  task slots at 100% saturation: reserve at least one idle slot (float, [R7])
  so a crash doesn't serialize the queue behind diagnosis. Tunable, but the
  default is <capacity.

## 7. Leverage-point ordering of the changes above

[R4], ranked by leverage rather than urgency — what to defend if effort is
constrained:

1. **Goals (highest)**: the factory's goal statement (v0 §14 metrics + "the
   orchestrator owns policy; agents are infrastructure") is a real lever;
   A1 (outcome sensor) is what keeps the goal honest.
2. **Self-organization rules**: M4/M5 self-modification is exactly [R4] #4 —
   define the *rules under which the factory may add/change its own
   structure* (which files, which gates, which tests) before expanding what it
   can touch; diversity of experimenters (eval cases, judges, advisory
   PR-Agent) is the raw material — keep it.
3. **Rules > information flow > loop strengths > parameters**: event-enum and
   `apply` changes (rules) beat prompt tuning; routing outcome data to the
   operator (A1–A3) beats new caps; budget-cap numbers are the lowest lever
   in the plan (Meadows: 99% of attention goes here — resist).
4. **Delays/buffers**: heartbeat vs. step-duration calibration and the idle
   slot (C4) are mid-list levers worth exactly one config pass each.

## 8. Structural-weakness checklist (run quarterly)

From [R1]+[R2]+[R3]+[R7], as questions with named evidence in this repo:

- Every loop: sensor exists? sensor *true* (ANOMALY clean)? actuator reachable
  from the viewer? delay small vs. rate of change (heartbeat/drain/poll
  intervals vs. step durations)?
- Variety count run (§2): observed disturbance classes vs counteraction
  classes, with slack? bad-tide eval cases passed or produced new classes
  (A7)?
- Escalation rate within variety budget, or is the human the bottleneck
  (§2)? Tier assignments still discriminating? Algedonic bypass alive for
  every essential variable (§2)?
- Verification-overhead ratio within its per-tier threshold (§6 C4, A8)?
- Second-order boundary review done this quarter — what are the metrics
  currently filtering out, and did any new policy cut choices without §2
  justification (§4 M6)?
- S2 still coordinating, not commanding? S4 scheduled, not incident-driven
  (A5)? S3\* spot audits actually running (§3)? S5 unchanged in identity?
- Any loop silently missing at a recursion level (task-level agents fan-out,
  §3 A6)?
- Any "unused" mechanism cut for efficiency in the last quarter? Any dormant
  control not exercised in a drill (C3)?
- Any KPI now used as a target rather than a cap (§4)? Any gaming signatures
  in the weekly second-order check (M4)?

## 9. Work summary

| # | Action | Where | When |
| --- | --- | --- | --- |
| A1 | Post-merge outcome loop (`OUTCOME_REGRESSION`) | `factory-core` event, `factory-github` observer, feeds Laya | M5 |
| A2 | Scope-drift rate aggregation in `status` | `factory-cli`/`factory-store` | M4 |
| A3 | ANOMALY parks scheduling | `factory-orchestrator` | M4 |
| A4 | Randomized post-merge spot audit (S3\*) | `factory-verify` + orchestrator scheduler | M5 |
| A5 | Scheduled eval + environment drift scan (S4) | `eval/` harness, Makefile/compose cron | M4 |
| A6 | Recursion check if agents fan out | task-level budget/lease semantics | M5 |
| A7 | Bad-tide adversarial eval cases (novel-disturbance classes) | `eval/cases.jsonl` additions; feeds §2 variety count | M4 |
| A8 | Verification-overhead ratio + per-tier threshold, algedonic | `factory-store` cost queries, `status`, budget gate | M4 |
| M2–M4 | Metric policy: caps+satisficing, reviewer rotation, post-hoc judge weights, gaming signatures | Laya scoring + `status` | M5 |
| M6 | Quarterly metric-boundary review + choices test for new S5 policy | `docs/` review ritual, `plans/` decisions log | ongoing |
| C1–C5 | Token lifetime vs. human latency; fault-inject API drift; drill dormant controls; overhead-ratio gate; idle-slot float | `factory-exec`/`factory-github`/config | M4 |
| §7#2 | Self-modification rule set (what the factory may change about itself, and the gates) | `docs/specs/` new spec at M4 exit | M4→M5 |

Everything here is regulation-layer work: no change to the event-sourced core,
which is the correct cybernetic call — the core *is* the sensor organ; changes
to it go through the event enum like everything else.
