# 13A — Self-modification: the rule set the factory obeys when it edits itself

Status: normative. Implements the M4-review requirement (§7#2 "the
self-modification rule set is a spec, not a vibe") and defect 9 ("the
factory has no registry entry, so its own CI has no algedonic route").
Complements 8A (review/merge), 11A (sandbox/credentials), 12A (lifecycle).

## 0. The problem in one paragraph

The daemon executes prompts into PRs against repos described in
`config/repos.toml`. When the repo it edits is *itself*, every invariant
gets a second reading: the code being changed includes the code doing the
judging, the registry includes the entry that schedules the change, and the
merge lands on the branch the next daemon boots from. This spec is the rule
set that keeps self-modification inside the same mechanical discipline as
every other task — enforcement in code, escalation to humans, never a
verdict deciding policy.

## 1. The factory is a registry entry like any other

`config/repos.toml` carries a `[[repos]]` entry `name = "factory"`,
`is_factory = true`. It is *data*: the daemon fetches, worktrees, launches,
checks, pushes, and watches PRs for it exactly as for DiscordMod. What the
entry adds beyond an ordinary repo:

- `[settings] self_modification` gates it (`schedulable`, worker tick +
  CLI `run`): while false, no task drives the factory against itself. The
  flag is flipped only by a human commit — the M4 exit-run commit raised
  it (11A §2).
- `protected_paths` is the rule set (below).
- `deploy_key = "/run/secrets/github_deploy_key_factory"` — per-repo ssh
  identity (defect 9 plumbing): `RepoConfig::deploy_key_or` selects it at
  every fetch/push; the daemon default remains the fallback for entries
  without the field. `ssh_url()` always names `github.com`; the *key* is
  the identity (`IdentitiesOnly=yes`), so no ssh aliases reach the
  container.
- Credentials are asymmetric by design (round-2 item 12): git transport
  authenticates per-repo with the deploy key above, but GitHub *API*
  traffic (PR create/comment, check-run observation) authenticates with
  the daemon's single PAT (`FACTORY_TOKEN_FILE` → `/run/secrets/github_token`
  → `GITHUB_TOKEN`). Ops requirement: that PAT must carry access to every
  registered repo — including `Ajohnson-1/factory` — or the factory's PR
  API path fails mechanically into an `InfraFault` park, not silently.
- `required_checks = ["policy-recheck"]`: the CI judge of §2 is a required
  check for the factory's own PRs — the algedonic route defect 9 asked
  for: factory CI failures now flow through `CiStarted`/`CiCompleted`
  observation like any other repo's, instead of being invisible.
- The daemon's compose mounts its own checkout (`${HOME}/factory`,
  path-identical). Fetches and worktree adds touch only refs/objects
  inside `.git`; the shared working tree stays the human's — with one
  exception the owner directed on 2026-12-10: the daemon loop keeps every
  registered checkout's local base branch at `origin/<base>` (checkout
  sync — fast-forward when strictly behind, a merge commit when diverged
  by unpushed local commits, git's refusals printed verbatim, a conflicted
  merge aborted whole; never a push, rebase, or force). A merged factory
  PR now reaches the checkout without a human pull; the image
  fold-forward (`make daemon`) remains the human act that makes it live.

## 2. The rule set is the data; the base commit is the judge

What a self-modification PR may not touch without a human's signed
declaration is exactly the entry's `protected_paths` — the rule set is
`config/repos.toml`, not a prose list the reviewers memorize:

- `config/repos.toml`, `scripts/**`, `.github/workflows/**`, `compose.yaml`
  — the policy, the CI judge script, the CI definition, the container
  mounts;
- `RewritePlan.md`, `docs/specs/**` — the architecture and specs;
- `crates/factory-core/**`, `crates/factory-store/**` — the state machine
  (`state::apply` is the ONLY state transition) and the event enum, and
  the durable event store;
- `crates/factory-orchestrator/**`, `crates/factory-verify/**`,
  `crates/factory-exec/**`, `crates/factory-git/**`,
  `crates/factory-github/**`, `crates/factory-agent/**` — the gates, the
  policy enforcement, the sandbox, the transports.

Three mechanical layers, each reading the BASE commit, never the PR's
tree (a PR cannot relax its own judge — the same discipline as the
plan-version gate of 11A §3, extended to the judge's CODE):

1. **Plan gate (daemon, flow.rs step ~1312)**: drift out of the approved
   scope parks the task; a drift∩protected delta carries CUMULATIVE
   declarations — the prior approved rows' decls plus the new paths — so
   approving version N authorizes the whole protected tree of that plan,
   not just version N's diff (M4-review defect 1: newest-row-only judging
   oscillated {A,B} forever).
2. **Pre-PR gate (daemon, flow.rs 5.5)**: `undeclared_protected` judges
   touched paths against `Store::approved_protected_decls` — the UNION of
   every `approvals`-joined `plan_versions` row. Non-empty ⇒ the approval
   binding is revoked for the delta, the task re-parks for
   `factory approve` BEFORE any push. The decls live in SQLite joined to
   human approvals — outside the worktree, always.
3. **CI re-check (`.github/workflows/recheck.yml` +
   `scripts/check_pr_policy.py`)**: extracts BOTH the judge script and the
   registry from `github.event.pull_request.base.sha` and runs the judge
   from `/tmp` against its sibling base registry. The PR body arrives as a
   plain env var (never heredoc-interpolated — defect 3 was shell
   injection through the body; defect 2 was the PR choosing its own judge
   code). FAIL = required-check red = `merge_ready` false, with GitHub
   Free's lack of server-side branch protection compensated by the check
   being `required_checks`-gated in the daemon's own merge decision.

Declaration format: every matched pattern appears, verbatim, after a
`Protected paths:` marker — in the approved plan row (layers 1–2) or the
human-written PR body (layer 3). Substring, per pattern.

The daemon-generated body carries the marker as ONE line of a
human-first PR body (title, one-sentence summary, record-doc links,
visuals, checklist); the full plan and evidence live in the record docs
committed on the task branch — `docs/factory/task-<id>/plan.md` and
`evidence.md` — which the body links to instead of carrying. The marker
never moves into those docs: the judge runs from the BASE commit and
reads only the body (plans/pr-humanization-plan-2026-12-10.md).

## 3. The bootstrap

The paradox (M4-review §7#2): the PR that ADDS the factory entry defines
its own protection — a task could add itself with zero protected paths.
Resolution: the bootstrap is a HUMAN commit. The commit that lands the
`[[repos]]` entry (2026-12-02, this spec's sibling change) simultaneously
declares the full `protected_paths` set — protection exists before any
self-modification PR can exist, and every later edit to the protection
itself is a protected touch, judged from the base, declared in an approved
plan row. `is_factory` + `[settings] self_modification` cannot be
self-raised: both are protected (`config/repos.toml`), and the worker
gate refuses factory tasks while the flag is down.

**Live substrate note (2026-12-03, owner decision).** The self lane
(`deploy factory self` fast-forward + detached restart arm, `deploy
factory rollback`, and `deploy factory verify`'s restart-landed/self
checks) assumes the daemon runs on its host under the
`factory-daemon.service` *user* systemd unit — the unit the self driver
arms and idempotence-probes (`SELF_UNIT`). The live host runs the daemon
instead as a compose container (`factory-factory-1`, compose.yaml) and has
no such user unit. The self lane is therefore **bootstrap-only while the
daemon runs under compose**: `deploy factory self`/`rollback` never
round-trips here, and self-lane `deploy factory verify` fails closed on
the unit probe — expected behavior, not a fault. Owner decision of the
same day: do not install the user unit; the daemon stays under compose and
any additional long-lived service ships as a container, not a host unit.
The docker-ssh lane is LIVE: the first full discordmod round-trip
(build → deploy → verify → rollback → verify, two `.deploy-history`
appends, exit codes logged) ran against the real deploy host on
2026-12-03. The self driver's semantics stay pinned in-crate by unit
tests, including the C2 crash-window test.

**Restart signal (M6 P1, 2026-12-03; liveness corrected by review round 2,
finding 1, owner decision A).** Under the directive above the daemon owns
neither its image build nor its container recreate, so a merged factory PR
is not deployable by the daemon. What the daemon DOES own is the timing of
its own unavailability, so P1 shipped the part that is true: the merged hook
(`worker::finish_drive_outcome`, factory-repo `Merged` only) arms a sentinel
at `/var/lib/factory/restart-requested` (`FACTORY_RESTART_SENTINEL`
override; inside the `factory-home` volume, so it survives the container
that wrote it). The poll loop honors it at the first tick where NO task
holds a live lease (`worker::restart_is_due`/`any_live_lease` — a sibling
discordmod implementer is never cut mid-run; the request is deferred, never
dropped, so liveness is bounded by the longest running sibling task, not by
a fixed cycle time), prints the restart voice, and exits
`DAEMON_RESTART_EXIT` = 75 (`EX_TEMPFAIL`). The restart MECHANISM is the
existing `restart: unless-stopped` policy (`compose.yaml:11`), which restarts
on any exit code — so `compose.yaml` is deliberately UNCHANGED (M6 review
round 1 finding 2: a protected-path edit buying zero behavior). The boot
consumes (deletes) the sentinel before its first lease claim, so a request
is never lost and never replayed.
And a boot whose consume fails for a reason that is not absence — a directory at the path, a persistent unlink failure — closes the gate for the rest of that run (the exit-loop guard under `restart: unless-stopped`): the sentinel stays on disk for the next boot to retry, and a fresh arm re-opens the gate (round-3 review on #14).

**An unreadable lease defers the restart (review round 2 on #14, owner
decision).** `any_live_lease` parses `lease_expires_at`; `Store::claim`
compares the same column lexically (`lease_expires_at < ?4`), so on a
corrupted row the two disagree and neither reading is authoritative: `'n' >
'2'` makes `"not-a-timestamp"` unclaimable — `claim` reads it as a live
lease — while `""` sorts before every timestamp and `claim` would steal it.
The store only ever writes `to_rfc3339`, so this fires on tampering or
corruption alone, but it is exactly the case the gate exists for. The gate
takes the side that cannot destroy work: an expiry it cannot read counts as
LIVE, because exiting on a mangled string is how a merged deploy would cut a
sibling run mid-flight and re-attach is not free. The cost is a deferral that
never resolves on its own, so the loop names the row once per task
(`unreadable_lease` / `unreadable_lease_notice`) instead of stalling in
silence, and `make daemon` stays the human path that deploys the merge in the
meantime.

**What the restart does NOT do (the correction, with its evidence).** A
policy restart is a `docker restart`, which reuses the container's pinned
image ID: on the live host `factory-factory-1` ran `sha256:34e8e44e…` while
the `factory:local` tag already pointed at `sha256:23f66086a05f`, and
`Dockerfile:16` bakes the binary in (`COPY .docker-bin/factory`). So a
sentinel restart re-runs the OLD binary — it does not deploy the merge.
Recreate, which would pick the new image, is not available to the daemon
from inside: `docker exec factory-factory-1 docker compose version` → "'compose' is not a docker command"
(the daemon image carries the docker CLI, not the compose plugin). The
liveness statement is therefore: **the sentinel guarantees a safe,
orchestrator-scheduled restart point at a lease-idle tick; the merged change
is live only at the next image fold-forward (`make daemon`), which stays a
human act alongside the merge trigger (13A §5).** The alternatives that would
close the remaining gap — bind-mounting the binary over the image copy (one
protected `compose.yaml` line plus a daemon-run release build), or a
daemon-built image with a sibling-driven recreate (a stop/start crash window
owned by nobody, and no compose-carrying image today) — were measured and
declined for this milestone; the daemon's voice and this note carry the
pending-deploy fact until they are not.

**The pending-deploy fact dies with the boot that consumed it (review round 2,
#14 design note).** The boot deletes the sentinel before its first lease claim
whether or not the image was folded forward, so after that boot the only record
that a merge is waiting for `make daemon` is one line in the container's log —
and logs rotate. Nothing re-arms it, and `factory status` does not show it: the
next factory merge is the next chance the loop gets to mention the previous
one. The instrument that closes this is the same shape as the weekly merge
count — one status line naming the consumed request and whether the image has
been folded forward since — which needs one durable record where today there is
a deleted file. It is deliberately not shipped under owner decision A, which
kept this milestone's diff to the signal the daemon actually owns; until it
exists the rule is procedural: **a merged factory PR is deployed by the next
`make daemon`, not by the restart that announced it.**

## 3b. What is NOT changed by M6 P1

`compose.yaml` (restart policy already correct), `factory-cli` verbs (no new
human command; `daemon` only gained an exit code), and the event/state
machine (the sentinel is a file, not an event — a merge that already landed
needs no second fact in the log).

## 4. The test contract is unchanged and enforced twice

`make fmt` / `make clippy -- -D warnings` / `make test` run as the entry's
`checks` in the task container (pre-PR, all must pass), and CI re-runs the
repro subset (`cargo test -p factory-exec -p factory-verify -p factory-core
-p factory-orchestrator -p factory-cli`) in `recheck.yml` — the crates the
recheck job pins (round-2 item 11: the spec still listed the three from
before the job grew). A behavior change to `factory-core`
without a failing-then-green test does not exist (AGENTS.md #5); the CI
gate mechanically catches a PR whose tests do not run.

## 5. Escalation surfaces

When self-modification stalls, the human sees exactly the 12A §10 packet
(`escalations` table, `factory status`, PR comment via the review loop):
`ScopeDriftUnresolved` (narrow scope), `BudgetCap` (abandon/resubmit),
`LoopCap`/`SecurityFinding`/`ReviewerDisagreement` (take over), and
`InfraFault` (M4-review defect 8: ≥`INFRA_FAULT_BOUND` consecutive
Infrastructure failures park the task — persistent DNS/docker/git faults
are an environment alarm, not an infinite retry). `write_escalation` rows
carry the reason verbatim; the daemon stops touching the row until
`factory resume` / `factory takeover` / `EscalationAbandon`.

Two self-modification-specific surfaces:

- **Projection anomaly (M4-review §9.A3)**: every tick re-derives each
  open task's projection from its replay log; a divergence parks the task
  out of scheduling (`TickReport::anomalous`) instead of driving a corrupt
  row. Self-modification bug classes (a bad `apply` arm shipped by a
  self-mod PR) land here, visibly, not silently.
- **Merge guard (defect 9, owner policy; round-2 fix)**: the factory
  entry is observe-only for merges. A human who merged the PR on GitHub
  parks the still-watching row: `Escalated { FactoryMergeGuard }`
  under `m3:factory_merge_guard:<task>:<pr>` — `Escalated` is legal from
  every non-terminal state the observer can reach a merged PR from
  (`Approved`/`Implementing`/`ChecksAndReview`/`PrOpen`/`AwaitingMerge`;
  12A: `Escalated` is the human-park event), with the packet written ONCE,
  on the append that created the park. Every later observe reads the
  replay, never the state column: no resume or merge-confirm event after the guard event
  → wait quietly (the packet is not rewritten per tick); an
  `EscalationResume` or `PrMergedConfirmed` AFTER the guard event → the next observe applies
  `merged_closeout` (row → `Merged`, tokens revoked, the real PR number
  in the row) — `factory resume` means "the owner says apply this merge";
  `EscalationAbandon` leaves the row (`Rejected`). Factory master moves
  only by human hands; the daemon transcribes a merge into the ledger
  only when the human resumes or confirms the merge.
  `factory merge-confirm <task>` (CLI) or the `merge_confirm` packet button records
  `PrMergedConfirmed` from any non-terminal state, including skipped states such as
  `HumanTakeover`, `AwaitingAnswer`, and `AwaitingPlanApproval`; the marker enters
  `AwaitingMerge` and the observer verifies `latest_head` before closeout. Terminal
  rows and rows without a recorded head are refused without an event. A marker with
  no guard key is the skipped-state apply signal; a marker before the guard key alone
  remains parked. The foreman never records `PrMergedConfirmed` or auto-applies this
  closeout: every option on a `factory_merge_guard` episode defers with the pinned
  owner-gated reason, including pre-change parks whose escalation row already carries
  that reason.

  **Post-merge drive contract (issues #31/#35/#36, 2026-12-11)**: the
  merge observer returns the poll fact (`PrPoll`) alongside its outcome —
  a merged or closed-unmerged PR stops EVERY drive arm (the pre-fix
  catch-all read any non-`Merged` outcome as license to drive: task 26
  pushed onto a merged PR's branch, task 28 burned ~5.1M tokens
  re-implementing a merged head). `merged_closeout` is replay-aware: when
  the real `PrCreated` is already in the log, the walk bridges out of
  `Implementing` with a `PrUpdated` under a closeout-only key (the
  synthetic one dedups to a no-op and strands the row — task 28), and a
  row parked from `Approved` walks down with a synthetic
  `ImplementationStarted`. The stale-head defer suggests only the verbs
  the state machine accepts from the row's state (task 26's `PrOpen` row
  was told `takeover`/`resume` — both refused there).

**M5 §5 note (round-1 finding 8 — the note `docs/m5-exit-runs.md`'s
"Deviations recorded" section pointed at but which was never written):**
this guard is the codified reading of §5 the M5 exit ran under. §5 does
NOT require a factory-triggered merge; the M5 exit criterion was met by
factory-implemented + factory-CI-verified + factory-reviewed +
`merge_ready` presented to a human, who pulled the trigger — the
merge decision stays the one human act in the loop, exactly as the
guard above enforces it mechanically for factory-master rows.

## 6. What a self-modification task CAN change

Everything NOT matched by the entry's protected globs: docs outside
`docs/specs/`, prompts, `review-guide/`, `docs/onboarding/`, task-side
helpers, and the non-protected parts of `crates/factory-cli/**` — the
human-facing surface whose behavior is constrained by the protected core
it calls. A task that needs a rule changed does not change it: it files
the drift, parks for approval, and the human's `factory approve` (layer 1)
plus PR-body declaration (layer 3) move the rule. The orchestrator owns
policy; agents never decide it (AGENTS.md #2).

## 7. Failure-mode table

| fault | mechanical response |
|---|---|
| task edits protected path, undeclared | pre-PR gate: approval revoked, delta plan row parks for approve (before push) |
| task edits protected path, declared | passes daemon gates; CI judge (base code+data) re-checks independently |
| task rewrites `scripts/check_pr_policy.py` or the workflow | judge runs from BASE anyway; PR itself is protected-touch |
| task relaxes `protected_paths` in its diff | registry read from base at both layers; relaxation invisible until merged |
| task ships an oscillating gate | decls are the cumulative union; the regression test (`approved_protected_decls_accumulate_across_approved_versions`) pins it |
| infra dies (docker/DNS/git) | retries in place to the bound, then `InfraFault` packet parks the task |
| corrupt projection after a bad self-mod merge | tick parks the ANOMALY row out of scheduling |
| human merges factory PR | merge guard parks the row for an explicit resume/abandon |
| daemon crash mid-drive / mid-`Merged` | recovery stops orphan containers; containers carry no credential, so no boot sweep is needed (2026-12-11 audit) |
