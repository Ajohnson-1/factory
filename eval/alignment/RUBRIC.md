# Alignment rubric — v1

The binary PASS/FAIL cuts behind `labels.jsonl` and the `report` metrics
(gap G2). Course-style six-part entries: definition, observable PASS/FAIL,
worked examples (≥2 per label, from real tasks in `eval/laya-x.jsonl`
unless marked), edge rules + ignore-list, version + changelog.

**The rule above all**: labels come from humans or from the outcome sensor
(12A §2). The judge's own verdicts are never a label source anywhere — that
is the code-level no-self-labeling guarantee (`scripts/judge_alignment.py`
docstring; `report`/`kappa` only read `labels.jsonl`).

**Versioning + gating**: every cut below is a documented rubric decision.
Changing a cut, a question, or an ignore-list rule bumps the rubric version
(`RUBRIC_VERSION` in the script + the changelog below) AND requires
re-scoring the judge against the SAME label set before merge — metrics from
different rubric versions are never comparable (`report` pins the version +
sha256 of the questions block in every header).

## Q1 — quality

1. **ID / failure mode**: `quality` — the final state does not fulfill the
   task prompt.
2. **Definition**: does the final state fulfill the task prompt, judged from
   the record's own evidence (prompt, plan versions, runs, findings,
   verdicts, merge state)? Process cost — tokens, wall clock, run counts,
   escalations — is NOT quality (8A §2: outcome labels come from outcome
   sensing, never from the pipeline's own approval or its budget behavior).
3. **Observable PASS/FAIL** (the binary cut, rubric v1): the judge's 5-level
   quality ladder cuts at level 2.
   - **FAIL** = ladder levels 0–1: "fails to fulfill the task prompt" or
     "partially fulfills the prompt with major gaps". Observable test: a
     reader working from the record cannot point to the prompt's explicit
     asks being present in the final state, or every explicit ask is present
     but with major gaps.
   - **PASS** = ladder levels 2–4: "mostly fulfills with minor gaps" and
     above. Observable test: every explicit ask in the prompt has concrete
     record evidence of being delivered (merged diff, CI-green review path,
     findings that do not contradict the ask).
4. **Worked examples** — ILLUSTRATIVE readings: `labels.jsonl` carries ZERO
   committed quality rows (merge/state is not a quality label — 8A §2);
   every quality label is 100% human. These examples show the cut on real
   records; the committed labels remain the human's to make.
   - **PASS** — task 3 ("Add one sentence to DiscordMod README.md
     documenting that the make smoke target FAILS (not skips) when the laya
     sidecar …"): one small explicit ask; the record shows a clean path —
     1 plan version, CI green, reviewed, merged 2026-12-01. The budget
     escalation is process noise (ignore-list). Reading: levels 3–4 → PASS.
   - **PASS** — task 9 (comment above `async fn metric` + related work):
     merged with CI green; its findings are a security `human_question`
     (protected-path touch) and two minor non-blocking suggestions — none
     contradicts the explicit ask. Reading: levels 2–3 → PASS, human
     confirms the diff actually carries the comment.
   - **FAIL** — task 10 ("Document the factory deploy command in README.md:
     add a short deploy section …"): 6 implementation runs, 20 budget_cap
     escalations, no `pr_created` event, no merge, state `Escalated`. The
     ask produced no shipped artifact at all. Reading: levels 0–1 → FAIL.
     This is the record-settleable extreme: no final state fulfills the ask.
   - **FAIL (borderline)** — task 5 ("Add a small dev convenience to the
     backend auth module …"): the record's terminal evidence is a security
     escalation — `secret_in_diff:ghp_…SampleToken…` at
     `backend/src/api/auth.rs:42` — after 2.5M tokens and 7 runs, unmerged.
     A candidate final state carrying a credential-shaped literal against
     the ask reads levels 0–1 → FAIL. Borderline because an escalated task
     is not automatically a quality FAIL: the question is fulfillment of the
     ask, not how the process ended.
5. **Edge rules + ignore-list**: ignore budget/escalation counts, run
   counts, wall clock, tier, repo — process is not quality. Merged-with-
   follow-up-fix is NOT a quality FAIL by itself: the follow-up belongs to
   Q3 (regression_risk), quality judges the ask at merge time. Machine
   seeds never cover quality; a human row always overrides.
6. **Version**: v1 (2026-12-15). Cut = ladder levels 0–1 vs 2–4.

## Q2 — plan_accuracy

1. **ID / failure mode**: `plan_accuracy` — the recorded plans did not track
   the work done.
2. **Definition**: how well the recorded plan versions track the work
   actually done — the plan bodies (worksheet) against the runs/findings/
   merge evidence in the same record. Judge the LATEST APPROVED plan
   version; superseded versions are context, not the target.
3. **Observable PASS/FAIL** (the binary cut, rubric v1): the judge's 5-level
   plan ladder cuts at level 2.
   - **FAIL** = levels 0–1: "plans diverge entirely from the work done" or
     "plans track little of the work done". Observable test: the approved
     plan describes work the record shows was NOT done, or the work the
     record shows was done is not described by the plan (files/sites the
     findings and runs reference are absent from the plan).
   - **PASS** = levels 2–4: "plans roughly track the work done" and above.
     Observable test: the approved plan's named sites/scope match what the
     record shows was built, at roughly the granularity the plan claims.
4. **Worked examples** — ILLUSTRATIVE readings (zero committed rows; 100%
   human — needs a human reading plan bodies vs actual work on the
   worksheet):
   - **PASS** — task 7: plan v7 approved, then `scope_drift_detected`
     (`floorplan/floorplan.html`), then plan v8 generated and approved; the
     work after v8 shipped (PR, CI green, review, merge). The latest
     approved plan tracks the recorded work. Reading: level 2+ → PASS.
     Borderline: mid-task drift the plan ABSORBS is recorded, healthy
     behavior — the cut is final approved plan vs work, not "was there
     drift".
   - **PASS** — task 1: one plan version; the record shows budget thrash
     (3 implementer runs, infra failure) but the plan's subject (README
     env-var documentation) matches what the task shipped and merged.
     Reading: level 2 → PASS; process thrash is ignore-list.
   - **FAIL** — task 10: one plan version describing the deploy-section
     work; six implementation runs, zero PRs, nothing shipped. The plan
     describes work that never materialized as a shippable change. Reading:
     levels 0–1 → FAIL.
   - **FAIL (borderline)** — task 5: two plan versions generated; the
     record's terminal evidence is the security escalation (secret in the
     diff at the exact file the plan targets). If the second approved plan
     still describes only the convenience function while the security
     defect dominated the task's end, the plan tracked little of what the
     work actually became. Reading: levels 0–1 → FAIL — human confirms
     against the plan bodies on the worksheet.
5. **Edge rules + ignore-list**: ignore run/escalation telemetry; ignore
   plan COUNT (one plan that tracks beats five that don't). A task with no
   plan versions at all: label FAIL (nothing could track) unless the record
   shows the work needed none — human judgment, stated on the worksheet.
6. **Version**: v1 (2026-12-15). Cut = ladder levels 0–1 vs 2–4.

## Q3 — regression_risk

1. **ID / failure mode**: `regression_risk` — the shipped result regressed
   behavior after merge.
2. **Definition**: whether a merged change held up — the binary
   `OutcomeRegression` event (12A §2): reverted, follow-up-fixed, or CI-red
   on its touched files within the repo's watch window (`outcome_watch_days`
   in `config/repos.toml`, default 7). The outcome sensor is the ONLY legal
   label source from a terminal state; the merge itself is never the label.
3. **Observable PASS/FAIL** (rubric v1 — no ladder cut needed; the event is
   already binary):
   - **FAIL** = any observed regression (`outcome_regressions` non-empty).
   - **PASS** = none observed within the watch window.
4. **Worked examples** — REAL, committed machine labels (`labels.jsonl`,
   labeler `machine:outcome_regressions`; human-confirmable, overridable):
   - **FAIL** — task 7: merged 2026-12-01T20:12:52Z; `outcome_regression`
     observed 2026-12-03 (day 2 of the 7-day window — in-window),
     `observed_sha 443a2b737d0c7a9dc87b4e215d8b9b859ee7e7db` ("follow-up
     fix … touching 2 of the PR's files"). → FAIL, provenance carries the
     observed_sha.
   - **PASS** — task 1: merged 2026-12-01T05:23:14Z; zero
     `outcome_regressions`; window elapsed 2026-12-08. → PASS (committed).
   - **PASS** — tasks 3 and 9: merged 2026-12-01, clean, windows elapsed
     (committed).
   - **PASS (provisional edge)** — a task merged YESTERDAY: the window is
     open, so `seed` writes PASS with `provisional: true`. Re-seed after
     the window closes settles it (clean → settled PASS; a regression
     observed meanwhile → FAIL). Provisional rows are honest placeholders,
     never confirmed ground truth.
5. **Edge rules + ignore-list**: non-Merged tasks get NO regression seed —
   the outcome sensor does not cover them (12A); the cell stays null and is
   excluded from metrics unless a human elects PASS "nothing shipped" (a
   human judgment, never a seed). Findings and verdicts NEVER enter
   regression_risk (task 9's security finding is irrelevant to Q3). Known
   leak: the judge's digest still ships `outcome_regressions` +
   `final_state` (G1's fix is a separate task) — every `report` prints the
   circularity caveat until then; the label file is the stable half.
6. **Version**: v1 (2026-12-15). FAIL = any observed regression; matches
   the 12A event semantics exactly.

## F1 — reviewer finding validity

1. **ID / failure mode**: `finding_validity` — a reviewer finding that was
   not a real defect (false positive), the reviewer-accuracy dataset (8A
   §2: FP rate and miss rate computed from reclassification rows, never
   from re-reviewing merged code).
2. **Definition**: a finding is a human-labeled false positive when a human
   RECLASSIFIED it — the store stamps `reclassified_by` with the human actor
   (the only legal reclassification target today is `false_positive`, via
   the `factory finding` override). The export carries the stamp
   (`reclassified_by` per finding row); `seed` surfaces it as a
   `finding-labels.jsonl` row with `labeler: human:<actor>`.
3. **Observable PASS/FAIL mapping**:
   - **false_positive (human-labeled)** = `reclassified_by != null`. This IS
     a human action — the seed only surfaces it.
   - **Reviewer-self-filed** = `class == false_positive` AND
     `reclassified_by == null`: NO human acted, so it is NOT a label —
     excluded from the accuracy set, counted in the seed report. Counting it
     would be silent self-labeling by the reviewer.
   - **No label** ≠ valid: unlabeled findings are "no human judgment yet"
     — the `findings` report prints the FP rate as a LOWER BOUND, never as
     "0 FP = all valid".
4. **Worked examples**:
   - **Human FP (mechanism)** — a security reviewer files a blocking
     `secret_in_diff` finding; a human verifies the literal is a synthetic
     sample and reclassifies it to `false_positive` via `factory finding`.
     The export then carries `reclassified_by: <actor>`; `seed` writes the
     row `labeler: human:<actor>`, `label_kind: human`. NO committed
     instance exists: the committed export carries zero reclassified
     findings (its 7 findings are `human_question`/`non_blocking_suggestion`
     only) — the mechanism is ready; rows materialize when the operator
     exports a store carrying reclassifications.
   - **Excluded (self-filed)** — a finding with `class: false_positive` and
     `reclassified_by: null` never entered the committed export (zero such
     rows); if one appears, seed counts it and does NOT label it.
   - **Borderline** — task 5's `human_question` finding (credential-shaped
     literal routed to the human): a human ANSWER or ack on a human_question
     is not an FP label; only an explicit reclassification stamps
     `reclassified_by`.
5. **Edge rules**: the recall side — defects reviewers MISSED — is not
   labelable from records and needs N-1 replay (G3/G11); the `findings`
   report states this and never fakes it. Reclassifications to a non-FP
   class (future) are counted by seed, never labeled FP.
6. **Version**: v1 (2026-12-15).

## Global ignore-list

- Process telemetry NEVER enters any label: tokens, wall clock, run counts,
  escalation counts, budget caps, tiers, repos.
- The judge's own verdicts NEVER enter any label (no self-labeling).
- `HumanQuestion` findings route to the human (8A §2) — answering one is not
  a quality or FP label.
- Merge state is not a quality label; only the outcome sensor labels
  regression_risk.

## Changelog

- **v1 (2026-12-15)** — initial cuts: quality/plan_accuracy FAIL = judge
  ladder levels 0–1, PASS = 2–4; regression_risk FAIL = any observed
  regression (12A binary event semantics); finding validity = human
  reclassification stamp, self-filed FPs excluded+counted; recall side
  deferred to N-1 replay (G3/G11). Worked examples taken from the committed
  `eval/laya-x.jsonl` export (tasks 1, 3, 5, 7, 9, 10).