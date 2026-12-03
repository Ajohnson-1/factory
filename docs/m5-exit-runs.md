# M5 exit runs

Same discipline as `docs/m4-exit-runs.md`: verbatim artifacts, honest gaps,
no post-hoc polish. Date: 2026-12-03. Branch: `m5-selfmod-outcome`.

## X1 — factory self-task: document `factory deploy` in README.md (Tier 1)

The M5 exit criterion: the factory turns a prompt about **itself** into a
factory-reviewed, factory-verified PR. Daemon = branch build
(`make daemon`, image `factory:local` from `m5-selfmod-outcome`), repo row
`factory` in `config/repos.toml`, `self_modification = true` flipped for the
run.

**Prompt** (`make cli ARGS='run … --repo factory'`):

> Document the factory deploy command in README.md: add a short deploy
> section to the ops/dev-loop area covering the stages
> (build/deploy/rollback/verify/self), that it is a daemon-side CLI (task
> containers have no docker socket), the registry [repos.deploy] fields that
> configure it, and the DEPLOY_HOST env requirement for the docker-ssh
> driver. Docs-only change.

**Plan**: planner (Tier 1, container `factory-task10-planner-0`, egress =
LLM endpoint only, worktree read-only) produced a scope of `README.md`
exactly, declared protected paths `none`, and five acceptance criteria
naming every stage, the exit-code contract, the daemon-side rationale
(11A §2: no docker socket / no deploy key in task containers), the
`[repos.deploy]` field set, the resolution chain defaults < `DEPLOY_*` env
< registry, and the no-guess rule when `[repos.deploy]` is absent. Head:
`443a2b7…` … plan hash `782521cc2a5776…` bound at `factory approve 10`.

Honest note: the plan-approval gate is interactive stdin (`approve |
reject | changes <notes> ?`); the one-shot `make cli` container has no tty,
so the run aborted at the gate ("stdin closed before the human decided")
and the human approved out-of-band with `factory approve 10`. The
interactive-first flow still holds — the fallback path is the documented
one.

**What the run caught (before the PR even opened)**: task 10 sat Approved
while the daemon printed `tick claim cap 1 reached` every tick. The C5 cap
as first wired counted *every* claim, and the board carried an
indefinitely-parked `AwaitingMerge` row (task 4, DiscordMod PR #19, waiting
on a human since 2026-11-25) whose per-tick merge-poll claimed, watched,
released — and ate the cap. Every launch-capable row behind it starved
forever. Fix `36f9caa`: the cap credits **launch-capable claims only**
(`launch_eligible`: Approved/Implementing/PrOpen/ChecksAndReview);
human-parked walks and the `AwaitingMerge` poll spend no credit. Pinned by
`claim_cap_gates_launches_and_human_parked_rows_never_spend_credit` +
`launch_eligible_credits_only_container_launches`. This is exactly the
failure class C5 exists to bound — caught by watching, not by the float
itself.

**Implementation**: run 1 (`factory-task10-implementer-1`) committed
`cf5c491 factory(task-10): impl — document factory deploy in README` on the
task worktree branch, then the drive escalated at the Tier-1 token budget
(1,187,716 tokens — 21 turns, 25 tool calls; no loop: the local model
re-sends a large context every turn, and the budget gate fired between the
commit and the push). `factory escalate 10` (EscalationResume — note the
CLI split: `resume` is AgentResume for AwaitingAnswer/Stopped, `escalate`
is the Escalated path; first attempt via `resume` died with "Escalated
cannot handle AgentResume", exit 2) re-drove from `Implementing` under a
fresh budget.

Two control-loop findings the exit run produced, both fixed on this branch:

1. **C5 starvation** (above) — fixes `36f9caa` + the credit increment.
2. **Swallowed octocrab errors**: the boot-time outcome probe for task 9
   printed `outcome probe failed (github api: GitHub)` — `octocrab::Error`
   variants display only the variant name; the HTTP status/URL hide behind
   `source`. `factory-github` now renders the full source chain
   (`api_err`, all 16 call sites, pinned by a test); the fault itself was
   transient (both reads reproduce 200 OK with the same token, in-container).
   Terminal-row fault printing (SeamFix) kept the regulator unlatched
   exactly as designed — no `REGULATOR-FAULT` line, one fault per boot at
   most (day throttle is process-local; boots are rare).
3. **Budget escalation stranded finished work — twice over.** The
   implementer run finished clean (`exit 0`, committed, verdict
   parseable), then the post-run budget check escalated the task BEFORE
   the drive's push+PR step: `cf5c491` sat unpushed on the task worktree,
   and `factory escalate` (resume) could not move it — the pre-dispatch
   gate escalates again from `Implementing`, and its dedup key
   `budget:{task}:{name}` was already consumed by the FIRST escalation,
   so the re-escalation collided into total silence: no event, no state
   change, no log line, the row spinning in `Implementing` every tick.
   Fixes (this branch): the budget key rides the replay tail (round-2
   item 4 precedent; regression test
   `budget_re_escalation_after_resume_parks_instead_of_spinning`); the
   post-run check is gone — exhaustion fires only before a LAUNCH
   (attempt gate, review-dispatch gate in `review.rs`), push+PR launch
   nothing and now always complete; and the token caps were recalibrated
   to the local endpoint's measured cost (one clean 21-turn docs run =
   1,187,716 tokens against the 1M Tier-1 cap; caps tripled, other
   dimensions untouched — M2's live-data tuning precedent, reasoning in
   `factory-core/src/budget.rs`). Known accounting gap recorded, not
   fixed: planner runs execute CLI-side and have no run row, so planner
   tokens are absent from `usage` — every tier's true spend is understated
   by roughly one planner run.

**CI / review / merge**: the daemon pushed `factory/task-10` (head
`ec8c407` after the fix-batch dropped a stray `core.4702` core-dump from
the tree — net diff README.md only) and opened **factory#4**. CI
`policy-recheck` ran against the base commit's policy file and returned
`success` on that head. Review dispatch was `DispatchReviewers { roles:
["correctness"] }` — Tier 1 runs correctness-only by registry design; the
maintainability gate (which pinned Tier-2/3 gating in unit tests) is not
a Tier-1 requirement, so its non-participation here is the configured
behavior, not a gap. The correctness reviewer approved on the frozen
head and posted two findings to the digest: one `major/human_question`
that is exactly right — the PR's BASE (master) predates the
`factory-deploy` crate the new README section documents, because this
docs task branched off master while the crate shipped on the M5 branch
(`m5-selfmod-outcome`, PR #3, merged right after); one `minor` suggestion
on the `[repos.deploy]` field list. `merge_ready` comment posted for
`ec8c407`. The human pulled the trigger: **#4 merged as `2819b0c`** with
the merge guard doing its 13A §5 dance — the daemon observed the merge,
parked the watching row (`Escalated { ReviewerDisagreement }`, packet
written exactly once: "factory master is owner-gated — resume applies
this closeout"), and `factory escalate 10` after the park made the next
observe apply `merged_closeout`: row → `Merged`, tokens revoked, the real
PR number in the row. (A resume recorded BEFORE the guard event is still
`Parked` — exercised live when an earlier resume landed a tick before the
park; the guard waited quietly instead of misapplying it.)

**Outcome watching**: `outcome_watch_days = 7` — the daemon's observer
polls the merged PR's files vs post-merge commits daily; regression would
land an `outcome_regression` escalation packet + `outcome:` status line.

## X2 — export + judge on the live board

`factory export laya --out …` from the daemon DB volume: **10 tasks**, one
JSONL line each (events, plans, runs, findings/acks, verdicts,
escalations, outcome labels; redaction inherited at insert).
`scripts/judge_laya.py` against the live `discordmod-laya-1` sidecar
(`health` → `{"status":"ok","model":"convaiinnovations/laya-typed-decisions"}`):
**10/10 scored**, final report `eval/judge-report-20261203T043533Z.tsv`
(post-merge re-export `eval/laya-m5-merged.jsonl`, so task 10's row
carries its `Merged` outcome label: risk 1.74/4) — every
task `borderline` with regression_risk 1.74–2.00 / 4 (lowest: task 10, the
factory self-task at 1.74; highest: task 4, a PR sitting `AwaitingMerge`
at 2.00), rationale lines carry the sidecar's typed risk
score + primary category. `quality`/`plan_accuracy` are empty by design on
this host: the script leaves them blank unless the reply embeds a strict
JSON score block, and no external chat judge is provisioned here (the
local inference endpoint serves only the worker model; the sidecar's
typed decisions are the score source — operator-side, informational,
never events). A dead sidecar exits 2 before any call (tested in P6's
fault-injection batch). Re-exported and re-judged after the exit-run
merge so task 10's row carries its `Merged` outcome label.

## Deviations recorded

- 13A §5 human-merge reading: round-2 kept factory-master merges
  human-triggered; the M5 exit is met by factory-implemented +
  factory-CI-verified + factory-reviewed + `merge_ready` presented to a
  human, who pulls the trigger. (See 13A §5 note.)
- Plan approval interactive gate aborted under one-shot `make cli`;
  approved via `factory approve` (above).
- Docker-level launch failures (exit 125) are recorded as AGENT failures,
  not infrastructure: while the host disk was full, four never-started
  implementer attempts each burned an invocation slot and each reset the
  infra-fault streak's meaning. The streak bound still parked the task
  (five in a row, `InfraFault` park → `Escalated`), and the human resume
  path (`factory escalate`) worked — but the classification is wrong and
  stays a recorded follow-up (its own change, not this branch's fix).
  The Tier-1 invocation cap moved 6 → 8 with that reasoning written into
  `factory-core/src/budget.rs`; a disk-capacity drill joined the quarterly
  ops checklist (`docs/ops-quarterly.md` §Capacity).

**Live incidents, in order** (the exit run's real value — every one of
these was caught by the run, none by a unit test written beforehand):
disk-full host (check2 exit 101 → four docker-125 launches → daemon's own
rebuild nearly next); budget re-escalation dedup collision silencing the
task for ~25 min; post-run budget gate stranding a finished run away from
push+PR; octocrab rendering GitHub API errors as the bare string
"GitHub" (invisible causes in `pr_changed_files` probes); planner tokens
absent from `usage` (no run row, CLI-side); exit-125 transport failures
counted as agent failures against the invocation cap. All six have a
fix, a spec note, or a recorded-follow-up line above.

## P6 — live `factory deploy factory self` after the merge

After #4 and #3 merged, the self driver ran against the real runtime
clone. First attempt through `docker compose run … factory deploy
factory self` failed exactly the way the docs say it must — the
container's root uid vs the host-owned clone trips git's
dubious-ownership guard (exit 128), the stage refuses loudly, and zero
`.deploy-history` lines are appended. The documented invocation is the
host binary as the factory user: `./.docker-bin/factory deploy factory
self` printed `DEPLOYED 3de6fb8 sha=3de6fb85… clone=/home/factory/factory
restart armed via systemd-run factory-daemon.service in 2s`, exit 0, one
history entry, clone fast-forwarded to the merged master.

Two host-reality findings, recorded not papered over: (1) the systemd
user unit the self driver arms — `factory-daemon.service`, frozen from
the old daemon era — does not exist on this host; the Rust daemon runs as
a compose service, so the arm fires into a unit-less restart and the
running container is untouched (supervised by `restart: unless-stopped`,
image refreshed by `make daemon`). Wiring the daemon under that unit (or
retargeting the arm to compose) is the operator's call at the next
quarterly review — until then `self` on this host lands the clone but not
the restart. (2) Daemon-side self invocation (container git on a
host-owned clone) would hit the same dubious-ownership wall; harmless
today because scheduler-driven deploys are not wired yet, and the fix
(`git -c safe.directory=<dir>` on the self driver's invocations) belongs
with that wiring, not a silent hotpatch now.

