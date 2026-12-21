# Quarterly regulator review

The second-order review from the cybernetic management plan
(`plans/cybernetic-factory-management.md` §8, run quarterly; §4 M6 standing
defenses), made a standing ritual instead of a memory. Run it against the
live factory every quarter: the checklist below is §8 verbatim, evidence
names kept, grouped by the loop each question audits. The weekly
dormant-control drills (C3) are separate and already scheduled —
`docs/drills.md` is their home; this doc links them, it does not duplicate
them.

## Loops

- [ ] Every loop: sensor exists? sensor *true* (ANOMALY clean)? actuator
      reachable from the viewer? delay small vs. rate of change
      (heartbeat/drain/poll intervals vs. step durations)?
- [ ] S2 still coordinating, not commanding? S4 scheduled, not
      incident-driven (A5)? S3\* spot audits actually running (§3)? S5
      unchanged in identity?
- [ ] Any loop silently missing at a recursion level (task-level agents
      fan-out, §3 A6)?

## Variety

- [ ] Variety count run (§2): observed disturbance classes vs counteraction
      classes, with slack? bad-tide eval cases passed or produced new
      classes (A7)?

How to run the count (§2): list the task-disturbance classes actually
observed in the event log (crash, lease loss, CI red, scope drift, security
trigger, API-shape change, …) and the counteraction classes the daemon
actually has (fix batch, rerun, re-plan, park, escalate-packet, resume,
takeover). If observed classes > counteraction classes, the residual is
*mathematically* unmanaged — the response is a new counteraction class or
new attenuation, not a harder-working human. Target the 15-vs-10 posture
(counteraction classes above observed classes = structural slack). Sensor:
events/human interventions per merged PR (`factory status`).

## Escalation/algedonic

- [ ] Escalation rate within variety budget, or is the human the bottleneck
      (§2)? Tier assignments still discriminating? Algedonic bypass alive
      for every essential variable (§2)?

Bypass paths to confirm live, one per essential variable (§2):
`BUDGET_EXHAUSTED` (budget), `security_escalations` (policy), ANOMALY
(liveness), merged-with-good-outcome (A1's post-merge loop). A tolerance
without an algedonic route is the missing forest for the dashboard in
embryo. Tiering is the attenuation stage: if 90% of tasks are one tier, the
classifier is attenuating everything into noise.

## Overhead

- [ ] Verification-overhead ratio within its per-tier threshold (§6 C4,
      A8)?

Ratio = tokens/human-minutes spent on review, CI, and re-planning vs.
implementation, per tier; regulation must stay affordable per tier *by
design*, not discovered at budget-exhaustion. Drill evidence for the
reserved cleanup budget: `docs/drills.md` step 6 — `CLEANUP_RESERVE_CENTS`
nonzero in source *and* in the shipped binary.

## Second-order boundary review

- [ ] Second-order boundary review done this quarter — what are the metrics
      currently filtering out (§4 M6)?

Green status does not mean no problem; it means no problem *in the taxonomy
you designed*. List what the current metrics filter out (quality beyond
tests, drift in agent behavior, prompt-quality decay) and pick one to
un-filter this quarter. The label effect is part of this review: check
whether tasks labeled low-tier get self-fulfilling thin plans.

- [ ] Any KPI now used as a target rather than a cap (§4)? Any gaming
      signatures in the weekly second-order check (M4)?

## Choices test

- [ ] Did any new policy cut choices without §2 justification (§4 M6)?

von Foerster's imperative is the S5 test for every new policy: *always act
to increase the number of choices*. Every new S5 policy must increase the
choice count or be justified against the §2 variety count — a new rule that
removes counteraction classes (fewer paths, narrower tiers, fewer commands)
is a variety cut and must be justified against that count, not against
convenience.

## Capacity

The host disk is a control boundary, not just an ops detail: the M5 exit
run's task died four ways from one full filesystem (task-check binaries
failed to write, `docker run` refused launches with exit 125 — landing in
the AGENT-failure taxonomy and burning invocation budget on runs that
never started — the daemon's own release build, and every sibling's
overlay snapshot). Check quarterly, and after any image rebuild streak:

- [ ] `df -h /` — below 90% with headroom for one full
      `cargo test --workspace` in a task container (a few GB).
- [ ] `docker system df` — the daemon's hourly housekeeping sweep (12A
      §11) already removes stopped/orphan `factory-task*` containers and
      dangling images, and `factory cleanup [--build-cache]` is the
      on-demand handle (post-crash, drills, disk pressure); what is left
      for the quarterly pass is judgment, not debris: tagged images no
      container references — the retired laya sidecar image was ~9 GB
      (removed 2026-12-08); old `ghcr.io/.../discord-bot:sha-*` layers
      from superseded deploys are the next to go (the append-only
      `.deploy-history` keeps the audit even when the local image is
      pruned — rollback to a pruned sha re-pulls or fails loudly, never
      silently) — and the builder cache (`factory cleanup --build-cache`;
      opt-in because it costs the next build its cache).
- [ ] Per-repo `*-target` cargo volumes are the growable ones:
      `*/debug/incremental` is safe to delete at any time (rebuild cost
      only). `factory-discordmod-target` reached 12 GB on this host.

## Error analysis

- [ ] Error-analysis tranche sampled + coded this quarter
      (`docs/error-analysis.md`): `error_analysis.py sample` + `code` over
      the newest exports, open signals resolved or carried in the tranche,
      frequency×harm report filed, fixed failures appended to
      `eval/cases.jsonl` via `add-cases`.

The quarterly error analysis is the second-order sensor for failure modes
themselves: open/axial coding over ~100 exported traces against the frozen
taxonomies, ranked by frequency×harm. Run it with `scripts/error_analysis.py`
(pinned by `scripts/test_error_analysis.py`); the procedure, crosswalk, harm
rubric, and the list of what still needs human coders live in
`docs/error-analysis.md`.

## Drills

- [ ] Any "unused" mechanism cut for efficiency in the last quarter? Any
      dormant control not exercised in a drill (C3)?

Drill schedule, commands, and recorded runs live in `docs/drills.md` —
follow them there; a quarterly review with no drill table behind it is
reviewing memory.

Record findings in the plans/ decisions log — the current log is
`plans/m5-plan-2026-12-02.md`.
