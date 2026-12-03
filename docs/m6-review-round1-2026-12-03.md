# M6 review round 1 (reviewer: independent audit of plans/m6-plan-2026-12-03.md vs the tree @ 7a20263)

Method: every factual claim and mechanism in the plan was checked against the
working tree, the live daemon, and `docs/m5-review-round{1,2}-2026-12-03.md`
(findings 8, 14 of round 1 are ancestors of this plan's P1/P2 — they were
honored, verified). Findings cite file:line or a reproducible command. The
plan text is the audit surface; code claims inside it are held to the same
standard as shipped code.

## MAJOR

1. **Baseline claim false: the daemon does NOT run the #11 image.**
   Plan line 3: "daemon running the #11 image". Reproduction:
   `docker inspect factory-factory-1 --format '{{.Image}}'` →
   `sha256:34e8e44e…` (created 2026-12-03T19:12Z, the #8/#9 rebuild);
   `docker images factory:local` → `23f66086a05f`, built ~53 min later
   (post-#11). The live daemon lacks `factory cancel` and still prints the
   old outcome footer — the drill record in this same PR says exactly that,
   contradicting the baseline two sections up. Correct the baseline to
   "daemon on pre-#11 image; restart pending, owner-approved-deploy needed";
   the restart is a live deploy and belongs in the plan's open items, not
   asserted as done.

2. **P1's restart mechanism is self-contradictory and over-specified.**
   P1 bullet 2 edits `compose.yaml` to `restart: on-failure:1`; the
   Sequencing section says "already `unless-stopped` (…already correct)";
   the DoD accepts either. `compose.yaml:11` today is `unless-stopped`,
   which restarts the container **on any exit code** — under it, rc 75
   conveys nothing to docker, the sentinel alone is the contract, and the
   proposed compose edit is a protected-path change (compose is protected,
   13A §2) buying zero behavior. Pick one: keep the policy, sentinel +
   honest exit voice, no compose change, no rc special-case — or justify
   `on-failure` (it would *stop* restarting on clean exit 0, changing
   crash-loop semantics for reasons the plan doesn't state).

3. **P1 ignores concurrent leases: a factory merge restarts running
   discordmod work.** `worker.rs:149-157` drives `Approved|Implementing|
   PrOpen|ChecksAndReview|AwaitingMerge` across all repos in one loop.
   Exit-immediately-after-`Merged` means a factory merge can kill a
   multi-hour discordmod implementer mid-run (their containers are
   siblings; the daemon re-attaches after boot via lease recovery, but
   re-attach ≠ free — in-flight tool runs die). The plan requires an idle
   gate: the restart sentinel is honored only when no task holds a live
   lease (same predicate claiming uses), otherwise deferred to the next
   tick where it is. Without it, P1's throughput promise trades away
   other lanes' throughput.

4. **P2's approve-voice signal is impossible.** P2: "if the task carries an
   `OutcomeRegression` or the store has a drift observation for it" —
   `state.rs:119-143`: `OutcomeRegression` is legal ONLY as a `Merged`
   self-transition ("the single legal transition out of a terminal state").
   A task at `approve` is pre-implementation and can never carry one. The
   observation that actually exists is the `scope_drift_detected` event row
   (`sqlite.rs:1074` `drift_stats`, keyed by repo, from
   `"type":"scope_drift_detected"`), which fires mid-implementation, not at
   approve. The honest approve-voice signal is the repo-level drift rate
   from `drift_stats()` (already computed for status) — name that, not a
   task-level event that cannot exist.

5. **Exit criterion contradicts its own milestone's actuator.** "zero human
   intervention beyond the merge trigger" — humans also run the plan Q&A
   and `factory approve` (worker skips `Received/Planning/AwaitingAnswer`;
   driving starts at `Approved`), and P2's stated lever is precisely the
   human tightening scope at approve ("the actuator is `approve`"). The
   criterion as written requires automating approve+merge (an S5 change the
   plan doesn't propose); reword to "beyond plan-approve and the merge
   trigger" — or put approve-automation in scope and say so.

6. **No measurement instrument for the exit criterion's headline number.**
   "≥ three factory PRs per week" — nothing measures weekly merge rate:
   `factory status` prints cumulative aggregates (drift/outcome/overhead),
   and no counter, line, or export field exists per week. Cybernetic rule
   the plan itself invokes for other numbers — no number without an
   instrument within reach. Pin the source: a `status` weekly-merges line,
   or "tallied from `factory export laya` timestamps at quarter review".
   Unmeasured exit criteria get declared met by vibes.

## MINOR

7. **Threshold story incoherent.** P2 warns at repo drift rate ≥ 0.4
   (default); the exit target is < 30%. An informational warning that only
   fires *above the target* cannot certify the target; the actual causal
   chain is warning → human tightens at approve → next plan drifts less.
   State the chain and pick the number deliberately (warning at the
   current 4/9 = 44% makes today's board warn; the 30% target is then
   human-side response quality, which is honest but should be said).

8. **P2's third test line doesn't parse as a requirement.** "registry
   threshold read is `max(1, drift_count)` (never a division-by-zero on an
   empty board)" — conflates the configured threshold with the rate
   denominator. The real empty-board behavior is already in the code
   (`drift_stats` emits no row for a repo with zero tasks — status prints
   no drift line); test the composition (threshold read from registry with
   default when absent), not a formula that isn't in the design.

9. **P3/P4 list work that this PR itself completes.** The drill rerun PASS
   and the §5b cancel step are recorded *in this diff* (#12); P4's DoD
   bullet "second drill run recorded PASS" is satisfied at merge, circular
   as a milestone item. Conversely P3's note is genuinely NOT done: grep of
   `docs/deploy-host.md` finds no `EHOSTUNREACH`/known-off mention — §5
   tells the day-2 gateway move story only. Keep P3 as a live doc task;
   mark P4 done-at-merge.

10. **P2 touches protected `config/repos.toml` without saying so.** The new
    `drift_warn_threshold` registry field lands in the protected set
    (AGENTS.md; 13A §2); the P2 PR must carry the `Protected paths:`
    marker with exactly that path declared. One line in the plan prevents
    the round-1-finding-8 class of surprise (13A §5 note that wasn't).

11. **"live within one lease cycle" under-defines liveness.** With the
    sentinel design, a change is live at the *next daemon boot*, which may
    be any number of ticks later behind active leases (finding 3's gate).
    Say "next daemon restart, which the sentinel guarantees happens at the
    first lease-idle tick" — "one lease cycle" implies a bounded delay the
    mechanism doesn't provide.

12. **Throughput target has no cost statement.** Three merged PRs/week on
    a registry whose factory entry requires 3 reviewers, where review
    rounds re-send the diff twice per round per reviewer, against today's
    measured overhead (status: Tier2 ratio 1.1 — verification already
    costs more than implementation). State expected token/rounds per
    merged PR so P1/P2 can't silently blow the A8 algedonic line while
    "meeting" the merge-rate target.

## What the plan gets right (verified, not complimentary padding)

- Baseline counts: `docker exec factory-factory-1 factory status` — 5 Merged,
  3 Rejected, 2 Cancelled, zero parked; PRs #8–#11 merged; `master` `7a20263`.
  Correct.
- The `cancel` actuator story: no other verb is legal from
  `Received`/`Planning` (`state.rs:249` `EscalationAbandon` from `Escalated`
  only; `HumanTakeover` set at `:251-257` excludes both) — the decisions-log
  entry is accurate.
- P1's diagnosis (compose-owned restart blocks self-deploy) is the real
  bottleneck; the deviation note in 13A §3 carries it honestly.
- P5 correctly files the quarterly variety count as operator ritual, not
  code; P3 item 2 (the #8 timeout fix) correctly closes with no action.
