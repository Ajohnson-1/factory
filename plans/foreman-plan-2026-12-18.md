# Foreman build plan — 2026-12-18

Spec: `docs/specs/15A-foreman.md` (decision record there; this file is
the build order). Owner-approved design grill 2026-12-18; first
milestone is the full loop against the live mess (spec §11).

## Ground truth this plan builds on (verified 2026-12-18)

- Live fleet: tasks 63/65/66/67/68 parked `Escalated{ResultsGate}`
  (spend ≥ tier cap, no PR); ~10 tasks (47/50/53/54/55-58/60-62/65/67/68)
  stuck on one root cause — task containers cannot create git objects
  (handoffs of 2026-12-16, all "commit blocked by container git
  provisioning", work complete + verified, uncommitted in worktrees);
  11/15 merged tasks carry outcome-regression packets.
- Reusable machinery: `OmpAdapter::run_role` one-shot launches (traces +
  redaction + usage), `record_in` append funnel, `notifications` outbox +
  bridge drain/post, `reconciliation_verbs`, `escalation_summary`,
  store replay/projection, compose service pattern (`factory`,
  `factory-discord`, `factory-eval`).
- Constraints honored: host = docker only (all gates via `make`);
  state transitions only via `apply` + event appends; mechanical gates
  (`spec_violations`, protected paths, PR policy re-check) untouched;
  tests are the contract (`make test` in-container).

## Phases

Each phase ends green (`make test` + `make clippy` in-container) before
the next starts. Units marked ∥ are parallelizable disjoint slices.

### P0 — Skeleton + watch-only (no LLM, no acts)

New crate `factory-foreman` (workspace member; deps: factory-core,
factory-store, factory-exec, factory-agent, tokio-free plain threads like
the rest of the tree), `factory foreman` subcommand, compose service
`factory-foreman` (DB volume, traces dir, docker.sock, omp config mounts;
no host network, no NET_ADMIN).

Units:
- ∥ **store**: foreman tables + typed accessors (`foreman_heartbeat`,
  `foreman_observations`, `foreman_episodes`, `foreman_diagnoses`,
  `foreman_questions`, `foreman_answers`, `foreman_acts`) in
  `factory-store`, with migration + replay-safe tests.
- ∥ **watcher loop**: tick (60 s, `FACTORY_FOREMAN_POLL_SECS`), heartbeat
  write, trigger sweep for `parked` + `stalled` (8 h, moving states, no
  live lease) → observations with dedup signatures.
- ∥ **liveness**: daemon tick reads heartbeat; `FACTORY_FOREMAN_EXPECTED`
  flag; `foreman_silent` notification enqueue (dedup per staleness
  episode) + clear-on-return.
- **operator verbs**: `factory foreman status|pause|resume` (pause flips
  a persisted flag the watcher reads every tick).

Exit: foreman container runs against the live DB; observations table
fills with the real cluster (git-provisioning signature ×N, ResultsGate
×5) within a few ticks; `docker stop factory-foreman` produces exactly
one `foreman_silent` Discord alert and clears on restart; `factory
foreman pause/resume` flips the flag; zero task-state writes (read-only
on task tables — asserted by test).

### P1 — Diagnosis + cluster packets

- ∥ **diagnosis layer**: `prompts/foreman.md` (verdict schema per spec
  §3.3); foreman-side `TaskSpec` builder (no worktree, github-only net,
  one `runtime_llm` egress, no token by default, `spec_violations`
  gate); one-shot run via the existing adapter path; redacted trace
  before verdict parse; usage extraction; parse failure = failed
  diagnosis, one retry, budget-counted.
- ∥ **clustering**: observations → episodes by `cluster_key` (verdict
  signature + failure-signature fallback); episode lifecycle
  (open → diagnosed → acted → closed).
- ∥ **packets**: `foreman_cluster` notification kind (store constant +
  bridge embed renderer + thread open + cross-reference of covered task
  ids); budget caps (20 diag/day, 2M/run, 10 packets/day, 48h
  re-escalation) enforced in foreman tables; cap exhaustion degrades to
  observe-and-report with an announcement.

Exit: with the live fleet, the git-provisioning cluster produces ONE
`foreman_cluster` packet on the factory channel listing the affected
tasks, root-cause hypothesis, and ≥2 options with the recommended verb;
no per-task spam increase; budget counters visible in `factory foreman
status`; a synthetic run exceeding 2M tokens is killed/accounted and
recorded as a failed diagnosis.

### P2 — Q&A (Discord + CLI)

- ∥ **bridge inbound**: `/ask` slash command (ephemeral ack) + thread
  questions on foreman packets → `foreman_questions` rows (actor
  `discord:<id>`, thread ctx stored); allowlist inherited from 14A §7.
- ∥ **answer path**: watcher picks up questions; deterministic store
  answer first (state/escalation/usage questions need no LLM); else
  `prompts/foreman_answer.md` scoped run; answer → `foreman_answers` →
  `foreman_answer` notification → bridge posts to originating
  thread/channel.
- ∥ **CLI**: `factory ask "<q>" [--task <id>]` (blocks ≤120 s, prints,
  non-zero exit on timeout).

Exit: `/ask why is task 65 parked?` on Discord (allowlisted user) gets a
grounded answer citing task events in the same thread; `factory ask
"what was tried on task 68?"` from CLI returns the run/fix-batch
history; questions from a non-allowlisted user are silently ignored
(test); Q&A runs decrement the daily diagnosis budget.

### P3 — Bounded acts + PR confirm (the full loop)

- ∥ **act engine**: codified preconditions of spec §5.1 as pure
  predicates over (episode, verdict, task log) with table-driven tests —
  resume (autonomous_ok, non-security, <2 resumes/task, not paused, not
  HumanTakeover), split (create narrowed task + abandon original), cancel
  (`CancelRequested` + close-out note), infra healing (env-level only:
  container re-provision/restart, sentinel clear — each an explicit
  named repair, no code edits); every act: event append (`foreman:`
  dedup prefix) + `foreman_acts` audit row.
- ∥ **PR confirm**: deterministic branch-completeness check (head
  exists, worktree committed, diff non-empty); `foreman_pr_confirm`
  packet + **Open PR** button (new bridge verb, actor recorded) +
  `factory open-pr <task>`; execution rides the existing push/PR
  machinery (deploy-key transport per M1 notes).
- **anti-loop guards**: resume/split caps, 48h re-escalation, pause
  kill-switch honored by the act engine (asserted by test).

Exit (spec §11, live fleet):
1. git-provisioning cluster: foreman diagnoses once, then either heals
   the environment autonomously (if within named repairs) or proposes
   the exact repair with the task list — one packet, not ten parks;
   **repaired by task 74 (2026-12-22): the blocker was the
   git-provisioning wall (implementer containers could not write the
   worktree under userns-remap); the fix retains `CAP_DAC_OVERRIDE` on
   the implementer launch shape, verified by
   `scripts/git_provisioning_probe.sh`;**
2. one ResultsGate task reaches a prepared PR packet; human clicks Open
   PR (or runs `factory open-pr`); PR opens through existing machinery;
   or the task re-escalates in the new format with a real hypothesis;
3. ≥1 autonomous resume or split exercised end-to-end with audit row +
   event + journal entry;
4. pause halts acts mid-flight (test + live demo);
5. Trilium journal note exists for each closed episode.

Ops: `make foreman-journal` mirrors foreman episodes to Trilium
`notes/factory/foreman/` (DB canonical; run after episode closes or on
schedule).

### P4 — Regressions, storms, hardening

- ∥ **regression loop**: `OutcomeRegression` → diagnose-first run →
  report; follow-up task proposal drafted in the packet (creation stays
  human-confirmed in P4; automation decision comes from live data).
- ∥ **storm detection**: ≥3 tasks / 24h shared signature → episode.
- ∥ **infra trigger**: launch-failure rate, egress chain errors, disk
  pressure, restart sentinel.
- **Trilium mirror hardening**: outage never blocks (spec §9); journal
  entries enriched with verdict excerpts.
- **eval**: foreman cases in `eval/` (golden fleets: stall, storm,
  results-gate cluster) scored via the existing judge pipeline.

Exit: seeded regression and seeded storm each produce one examined
episode; `make eval` includes foreman cases; clippy/test green.

## Sequencing and dependencies

P0 → P1 → P2 → P3 is a hard chain (store before diagnosis before acts;
bridge kinds before packets render). P2's bridge work and P1's store work
are the only cross-crate couplings: `factory-store` notification kinds
are the contract between foreman and bridge. P4 items parallel after P3.

## Risks (recorded, with mitigations)

| Risk | Mitigation |
| --- | --- |
| LLM-picked acts vs non-negotiable #4 (mechanical security) | Spec §5.3: foreman never waives a gate; §5.1 preconditions are code; audit rows everywhere; tightening is a spec change |
| Foreman resume loop re-spending budgets (task-43 rule: resume = fresh planner budget) | ≤2 autonomous resumes/task all-time; 48h re-escalation; daily caps |
| Diagnosis containers with the repo PAT can push | No token by default; github-only egress; read-only diagnosis token recorded as hardening; `spec_violations` gates the launch |
| Two writers on one SQLite DB (daemon + foreman + CLI) | WAL + append-only funnel already proven multi-process (CLI-vs-daemon since M2); foreman holds no leases, never writes projections |
| Bridge becomes a single point for Q&A | Q&A is best-effort by design; CLI `factory ask` is the fallback path; daemon/worker untouched by any foreman outage |
| The live git-provisioning blocker is itself a factory-repo bug the foreman can't heal env-level | P3 exit accepts "proposes the exact repair" as success for that cluster; the repair itself ships as a normal task — **shipped: task 74 (2026-12-22), `CAP_DAC_OVERRIDE` on the implementer launch shape; cluster repaired** |
| Liveness check defers while a daemon tick blocks on a long synchronous agent run (P0 live run: task51's reviewer blocked the tick >10 min; a `foreman_silent` alert fires on the next unblocked tick, late but never lost — the dedup flag persists) | Dedicated monitor thread is a P4 hardening item; until then the check inherits the daemon's tick cadence, same as every other supervisory act |
| Diagnosis launches need the egress-chain sync, which needs the host netns (P1 live run: every launch failed `iptables -S DOCKER-USER: Could not fetch rules` under the original bridge posture) | The foreman joins the daemon's posture (host netns + NET_ADMIN); the chain it syncs enforces the policy — sync ≠ waive (spec §8 corrected in the same change) |

## Out of scope (spec §12)

Worker/daemon rewrites; human-wait/capacity watching; merge/approve/ack
acts; foreman code edits; TUI/web surfaces; laya/judge changes;
multi-host.