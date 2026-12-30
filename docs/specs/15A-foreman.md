# 15A — Foreman: proactive watch, diagnosis, and bounded action

Status: **planned** (2026-12-18, owner-approved design grill; not yet built).
Build plan with phases and exit tests: `plans/foreman-plan-2026-12-18.md`.

## 1. Purpose

The daemon drives tasks mechanically; when a task parks, a human gets a
reactive packet and must act. Nothing watches the *fleet*: identical
blockers pile up as per-task noise (2026-12-16: ~10 tasks stuck on one
container-git-provisioning failure, each with its own handoff), parks
recur without diagnosis (2026-12-18: tasks 63/65/66/67/68 all
`Escalated{ResultsGate}`), outcome regressions land unexamined (11/15
merged tasks regressed), and nobody can answer "what's the story on task
65?" without reading raw status output.

The foreman is a long-lived supervisor service that:

1. **watches** the fleet for parks, stalls, regressions, failure storms,
   and infra health;
2. **diagnoses** — clusters identical blockers, runs bounded read-only
   agent investigations, and works out root causes;
3. **acts within codified bounds** — resume, split, cancel, and infra
   healing without a human; preparing (but never executing) PR opens,
   which need one click from a human;
4. **answers questions** on Discord and CLI, grounded in the event log
   plus agent digs;
5. **escalates to a human only with a real payload** — one packet per
   root-cause cluster: hypothesis, evidence, options with cost/risk, a
   recommendation — instead of another bare park notice.

Design stance: the foreman is part of the orchestrator, not a task agent.
It never runs inside a task sandbox, never touches repo code directly
(code changes go through the task pipeline like everyone else's), and
never relaxes a mechanical gate (§5.3).

## 2. Decision record (owner grill, 2026-12-18)

| # | Question | Decision |
| --- | --- | --- |
| 1 | Identity | **Split brain**: Rust watcher owns detection and acts; a separate LLM layer (one-shot omp runs) owns diagnosis, Q&A grounding, and packet prose |
| 2 | Deployment | **New compose service** `factory-foreman`, shares the factory SQLite volume (WAL, multi-process) |
| 3 | Triggers | Parked/Escalated; stalled progress; outcome regression; failure storms; infra health. **Not** watched: human-wait states (no nagging), idle capacity |
| 4 | Authority ceiling | Reversible acts. Autonomous: resume, split, cancel, infra healing, diagnosis, posting. **Human-confirm: open-PR and merge-confirm.** Never: approve, merge, ack security, bypass any gate |
| 5 | Q&A surfaces | Discord (`/ask` + thread questions) and CLI (`factory ask`); agent-grounded answers (logs first, read-only agent dig when the log isn't enough) |
| 6 | Escalation format | **New richer packet** (hypothesis/evidence/options/recommendation), cluster-level. Existing per-task packets untouched |
| 7 | Clustering | **One packet per root-cause cluster**; affected tasks listed inside |
| 8 | Foreman state | Own tables in the factory DB + every act appended to `task_events` (attributed, §9); Trilium journal mirror per cluster episode |
| 9 | Liveness | Heartbeat row; daemon alerts via Discord when the foreman goes quiet |
| 10 | Act gate | **LLM judgment within codified bounds**: the LLM picks the act; code checks legality, caps, and auditability — not reasoning (§5). Security gates stay mechanical and outside the foreman (§5.3) |
| 11 | Regressions | **Diagnose first** (read-only agent) before writing anything up |
| 12 | Diagnosis sandbox | Logs + store export + redacted traces + **GitHub read API**; no worktree, no writes |
| 13 | PR-confirm surface | **Both**: Discord button (new notification kind + verb) and a CLI verb |
| 14 | Journal | DB canonical; **mirror to Trilium** (`notes/factory/foreman/`) per episode |
| 15 | Stall threshold | 8 hours, moving states only, no live lease |
| 16 | Budgets | 20 diagnosis runs/day; 2M tokens per diagnosis; 10 cluster escalations/day; 48h re-escalation per cluster |
| 17 | First slice | **Full loop against the live mess** (§11) — watch + diagnose + bounded acts, exercised on today's parked tasks as the exit test |
| 18 | Name | Crate `factory-foreman`; service `factory-foreman`; CLI `factory foreman …`; Discord stays the existing bridge bot |

Implementation details decided without the grill (overridable):
notification kind names (§6), table names (§9), diagnosis prompt file
names (§3.3), the per-task autonomous-resume cap value (§5.4), foreman
tick period (§3.2).

## 3. Architecture

### 3.1 Split brain

```mermaid
flowchart LR
  subgraph foreman [factory-foreman container]
    W[watcher loop<br/>deterministic Rust] --> O[(foreman tables<br/>+ task_events)]
    D[diagnosis dispatcher] --> L[LLM layer:<br/>one-shot omp runs]
    L --> O
    O -->|acts via store verbs| S[(factory SQLite)]
    O -->|packets + answers| N[(notifications outbox)]
    O -->|episode journal| T[(Trilium mirror)]
  end
  S <-->|read/watch| W
  B[factory-discord bridge] <-->|drain/post| N
  Q[human] <-->|/ask, buttons, replies| B
  C[factory CLI] <-->|factory ask / foreman| S
```

The watcher is pure detection + bookkeeping + act dispatch: it reads the
same store the daemon writes, never writes task projections directly, and
only mutates task state by appending events through the existing store
funnel (`record_in`), exactly like the CLI verbs do today. The LLM layer
is stateless per call: prompt in, JSON verdict out, redacted trace written
before interpretation (the `OmpAdapter::run_role` discipline reused as-is).

### 3.2 Watcher loop

`factory foreman` subcommand in the existing binary/image; compose service
`factory-foreman` with the DB volume, traces dir, docker.sock, and the
same omp config mounts the daemon uses (it launches siblings). Tick
period: 60 s (config `FACTORY_FOREMAN_POLL_SECS`), each tick:

1. heartbeat write (§9);
2. trigger sweep over `open_tasks` + recent merged rows (§4) →
   observations;
3. cluster observations into episodes (§6);
4. dispatch diagnoses for episodes without a current one, within budget
   (§10);
5. evaluate act policy over diagnosed episodes (§5);
6. emit packets/answers/journal writes.

The foreman holds no task leases — it never drives a task, it only
appends human-equivalent verbs and waits for the daemon's next tick to
act on them.

### 3.3 LLM layer (one-shot omp)

New role prompts under `prompts/`:

- `foreman.md` — diagnosis tasking: event-log export + traces +
  container logs + GitHub read for the episode's tasks; verdict schema
  JSON: `{cluster_key, root_cause, confidence, evidence[], options[]
  {verb, cost, risk, recommended}, autonomous_ok: bool}`.
- `foreman_answer.md` — Q&A grounding: same inputs scoped to one task or
  question; answer text with event citations.

Runs go through the existing launch machinery: `OmpAdapter`-shaped
one-shot container (`omp -p --mode json --no-session …`), `TaskSpec`
built for foreman diagnosis (§8), `spec_violations` gate at launch,
redacted trace written before the verdict is parsed, usage extracted for
budget accounting. Verdict parse failure = failed diagnosis (counted
against budget, retryable once).

### 3.4 Surfaces

**Discord (bridge-mediated, same bot token, same allowlist):**

- `/ask <question>` slash command (ephemeral ack; answer posted when
  ready) and free-text questions in foreman packet threads;
- bridge routes questions into `foreman_questions`; the foreman answers
  into the outbox; the bridge posts the answer to the originating
  channel/thread;
- new notification kinds (§6) rendered as embeds; the PR-confirm kind
  carries an **Open PR** button (new verb, §5.2), and the `merge_confirm`
  kind carries **Confirm merge**, **Resume task**, and **Abandon task**;
- inbound authorization unchanged: guild match + user allowlist
  (14A §7). A question is read-only, but strangers are still ignored —
  fail-closed.

**CLI:**

- `factory ask "<question>" [--task <id>]` — writes a question row,
  blocks on the answer (timeout 120 s), prints it;
- `factory foreman status` — episodes, open diagnoses, budget usage,
  heartbeat age;
- `factory foreman pause` / `resume` — operator brake: pause suspends
  autonomous acts immediately (diagnosis and Q&A may continue); resume
  lifts it. Pause is the kill switch for §5 acts;
- `factory open-pr <task>` — the human half of the PR-confirm act (§5.2);
- `factory merge-confirm <task>` — records `PrMergedConfirmed` for an
  already-merged PR with a recorded head; terminal/headless rows are refused
  without an event, and the daemon verifies the head on the next observe.

### 3.5 State

See §9. The foreman's observations/diagnoses are its own tables; its
*acts* land in `task_events` where every other act lands, so the task log
remains the single history of what happened to a task.

## 4. Triggers

Evaluated each tick; each hit appends a foreman observation (dedup by
episode signature):

| Trigger | Fires when |
| --- | --- |
| `parked` | A row enters `Escalated` (any `EscalationReason`) since the last sweep |
| `stalled` | Moving state (`Planning, Approved, Implementing, PrOpen, ChecksAndReview, AwaitingMerge`), no event for ≥ 8 h, no live lease. Waiting-human states (`AwaitingAnswer, AwaitingPlanApproval, Escalated, HumanTakeover`) are excluded — the foreman does not nag about human waits |
| `regression` | `OutcomeRegression` packet exists on a `Merged` row not yet examined (diagnosis dispatched before any write-up, §11 P4) |
| `storm` | ≥ 3 tasks share a failure signature (`FailureKind` + normalized message) within 24 h |
| `infra` | Container launch failures (nonzero dockerd errors, refused launches beyond budget gates), egress chain sync failures, disk pressure, daemon restart sentinel observed |

Non-triggers (explicit): human-wait age, idle capacity, queue depth.

## 5. Act authority and codified bounds

The LLM may *recommend* any act in its diagnosis verdict. The watcher
executes an act only if **all** codified checks pass. The checks are
mechanical; the reasoning behind them is the LLM's, and is audit-logged
either way (diagnosis verdict stored verbatim next to the act).

### 5.1 Autonomous (no human)

| Act | Codified preconditions (all must hold) |
| --- | --- |
| **Resume** a parked task | Episode diagnosed; verdict `autonomous_ok`; reason is NOT `SecurityFinding` and no pending security escalation exists; task has < 2 prior foreman resumes (per task, all-time — a resumed row earns a fresh planner budget via the task-43 rule, so the cap is the anti-loop guard); episode not paused |
| **Split** a blocked task | Verdict recommends split; creates a narrowed follow-up task (`create_task`, prompt derived from verdict + original), then abandons the original (`EscalationAbandon`) — both event-logged; the follow-up is a fresh row with fresh budgets |
| **Cancel** a hopeless task | Verdict recommends cancel with evidence; appends `CancelRequested`; foreman posts a close-out note in the episode packet thread (what was concluded, why) |
| **Infra healing** | Environment-level repairs only: container/volume/host-state fixes within the foreman's own reach (re-provisioning task-container git config, restarting wedged task containers, clearing the restart sentinel). **Never repo code** — a code fix is a task like any other, with plan approval |
| **Diagnose / post** | Within budget (§10) |

Every autonomous act: appends the store event (dedup key prefixed
`foreman:`), writes a foreman audit row (act, episode, verdict excerpt,
ts), and is reflected in the next packet/journal entry.

### 5.2 Human-confirm

| Act | Flow |
| --- | --- |
| **Open the missing PR** (the `ResultsGate` "produce the result" path) | Foreman verifies the task branch carries a complete commit (deterministic check: branch head exists, worktree clean-or-committed, diff non-empty), prepares the PR body from the plan + verdict, posts a `foreman_pr_confirm` packet with an **Open PR** button. Human clicks (or runs `factory open-pr <task>`) → the existing push/PR machinery runs. The foreman never pushes by itself |

### 5.3 Never (mechanical, outside the foreman)

- Approve or reject plans; merge PRs; ack security escalations —
  security findings and reviewer disagreements never enter an autonomous
  path (the M3 discipline holds: a security finding is a human question);
- Bypass `spec_violations`, protected-path checks, the PR policy
  re-check, egress policy, or budget gates — these live in
  `factory-exec`/`factory-verify` and judge every launch and push
  regardless of who requested it;
- Write task projections directly, edit repo code, or mount host
  credentials beyond the existing mint paths;
- Act on a task in `HumanTakeover` (the human has the worktree; period);
- Record `PrMergedConfirmed` or auto-apply a factory-repo merge closeout.
  Every option on a `factory_merge_guard` episode defers to the human owner.

Tension note (recorded per the grill): decision #10 lets LLM judgment
pick acts, which sits awkwardly next to repo non-negotiable #4
("security is mechanical"). The resolution encoded here: the foreman is
orchestrator-side, its acts are ordinary event-appends, and every
mechanical gate stays exactly where it is — the foreman can request a
launch or a verb, never waive a check. If this ever proves too loose,
tightening §5.1 preconditions is a config/spec change, not a rebuild.

### 5.4 Anti-loop caps

- Max 2 foreman resumes per task (all-time) — beyond that the task
  re-escalates and only a human decides;
- Max 1 split per task;
- Cancel is terminal-by-nature; no re-cancel of cancelled rows;
- Re-escalation of one cluster: ≥ 48 h apart unless the diagnosis
  materially changed (new `cluster_key` evidence signature);
- Daily caps: 20 diagnoses, 10 cluster packets (§10).

## 6. Escalation packets (cluster-level)

New notification kinds in `factory-store`:

- `foreman_cluster` — the episode packet:
  ```
  ## Foreman — <cluster title>
  ### Root cause (hypothesis, confidence)
  ### Evidence (task list, key events/runs/traces refs)
  ### Options
  1. <verb> — cost — risk — [recommended]
  2. …
  ### Foreman status (what it already did autonomously, if anything)
  ```
  Posted to the repo's configured channel as a thread; affected tasks
  listed; buttons only when a confirm act is pending (`foreman_pr_confirm`).
- `foreman_pr_confirm` — the §5.2 packet with the **Open PR** button
  (new bridge verb; clicks recorded as `discord:<user id>` actor, same
  privilege parity as existing buttons).
- `foreman_silent` — the §9 liveness alert.
- `foreman_answer` — Q&A delivery (§7).

Existing per-task packets (`awaiting_answer`, `awaiting_plan_approval`,
`escalated`, `security_escalation`) are untouched — the foreman sits
beside them. When a cluster packet covers tasks that also have their own
park packets, the cluster packet cross-references them ("same blocker as
tasks 47/50/53") and the per-task packets keep working independently.

## 7. Q&A protocol

1. Question arrives: `/ask` or thread reply (Discord) → bridge writes
   `foreman_questions` row (actor, channel/thread ctx); or
   `factory ask` (CLI) → same table, actor `cli:<actor>`.
2. Watcher picks it up next tick. Cheap path first: deterministic store
   reads (replay, latest escalation, verdicts, usage) may answer without
   an LLM call — e.g. "what state is task 65 in".
3. If the log isn't enough (history questions, "why", code-level digs),
   dispatch a Q&A diagnosis run (§3.3, `foreman_answer.md`, scoped to the
   task) — counted against the same daily diagnosis budget.
4. Answer written to `foreman_answers`; bridge posts it to the
   originating thread/channel (`foreman_answer` kind); CLI prints it.
5. Answers cite events/runs by id. Secrets: the answer path consumes
   only redacted traces and store data — the existing redaction inventory
   applies; the foreman adds no new secret source.

Task-scoped agent answers carry the current legal reconciliation verbs. Before
delivery, the watcher checks action verbs in the prose against that list; an
out-of-state recommendation is replaced with a deterministic store answer. A
terminal task therefore says **Human reconciliation required; no task action is
currently legal** rather than recommending resume or merge confirmation.

## 8. Security posture

- Diagnosis containers: `TaskSpec` built foreman-side — no worktree, no
  repo mounts, github-only network policy, egress = github baseline
  (+ resolved LLM endpoint for omp's own model call, exactly one
  `runtime_llm` dest per 11A), env scrubbed to the existing allowlist,
  **no token file by default**. GitHub read uses the repo-scoped PAT via
  the existing read-only mount path (same deviation note as 11A §5:
  fine-grained PATs can't be down-scoped further); provisioning a
  genuinely read-only diagnosis token is recorded hardening, not a
  blocker. `spec_violations` judges the launch like every other.
- The foreman container itself: docker.sock + DB volume + omp config
  mounts (it is orchestrator-side); the daemon's network posture (host
  netns + NET_ADMIN) — the diagnosis launch path rebuilds the egress
  chain before every launch (11A §2 fail-closed ordering), and chain
  sync needs the host netns; the chain ENFORCES the policy, the foreman
  syncs it but never waives it (P1 live lesson 2026-12-18: the original
  bridge-network posture failed every diagnosis launch with `iptables
  -S DOCKER-USER: Could not fetch rules`); compose `restart:
  unless-stopped`.
- Allowlists: Discord Q&A inherits the bridge allowlist; CLI inherits
  CLI privilege. No new anonymous surface.
- Audit: every act and every diagnosis verdict is stored; the event log
  stays the task-history source of truth; the foreman journal (§9) is a
  human-readable mirror, never the source.

## 9. State, audit, and liveness

New tables (foreman-owned, same DB):

- `foreman_heartbeat(ts)` — written each tick;
- `foreman_observations(id, trigger, task_id?, signature, detail, at)`;
- `foreman_episodes(id, cluster_key, title, task_ids json, status, packet_msg_id?, at)`;
- `foreman_diagnoses(id, episode_id?, question_id?, kind, verdict json,
  usage json, trace_path, at)`;
- `foreman_questions(id, actor, surface, task_id?, text, status, at)`;
- `foreman_answers(id, question_id, text, source, at)`;
- `foreman_acts(id, episode_id, task_id, act, verdict_excerpt, event_dedup, at)` —
  the audit trail of §5.

Acts append to `task_events` through `record_in` with dedup keys prefixed
`foreman:` (idempotent under replay, same discipline as every other
append). Trilium mirror: one note per episode close
(`notes/factory/foreman/<episode>-<date>`), written via the Trilium MCP
path the daemon already mounts; the note is a mirror — the DB is
canonical, a Trilium outage never blocks the foreman.

Liveness: the daemon's tick reads `foreman_heartbeat`; when the foreman
service is expected (compose declares it; daemon flag
`FACTORY_FOREMAN_EXPECTED`) and the heartbeat is older than
3× the foreman tick, the daemon enqueues one `foreman_silent`
notification per staleness episode (deduped, cleared when the heartbeat
returns). Nobody watches a silent foreman.

Recovery: the foreman is stateless by construction — episodes and
observations are derived from the task log on every tick; a restart
re-derives. In-flight diagnoses are one-shot containers; their traces
survive, their unfinished work is simply re-dispatched if the episode
still needs it (budget permitting).

## 10. Budgets

| Knob | Default | Scope |
| --- | --- | --- |
| Diagnosis runs/day | 20 | diagnosis + Q&A-grounding runs combined |
| Tokens per diagnosis | 2M | hard cap per run (omp `--max-time` + usage check post-hoc) |
| Cluster packets/day | 10 | spam brake; overflow waits a tick |
| Re-escalation per cluster | 48 h | unless the verdict signature changed materially |
| Foreman resumes/task | 2 | all-time (§5.4) |
| Splits/task | 1 | all-time |

Counters live in foreman tables (daily reset by date); exhaustion of any
cap degrades the foreman to observe-and-report only, announced in the
next packet. Config overrides in `[settings]` of `config/repos.toml`
(foreman keys are global, not per-repo — one `[foreman]` section).

## 11. Milestones and exit criteria

Full detail in `plans/foreman-plan-2026-12-18.md`. The first milestone
is the **full loop against the live mess** (decision #17):

- **F1 exit**: with today's parked fleet as the test population —
  1. the container-git-provisioning cluster is diagnosed once and
     escalated once as a single cluster packet (not ~10 per-task parks);
  2. at least one `ResultsGate` task is either resolved (branch PR
     prepared + human-confirmed + opened) or re-escalated with the new
     packet format;
  3. `/ask "why is task 65 parked?"` on Discord returns a log-grounded
     answer;
  4. `factory foreman pause` visibly halts autonomous acts;
  5. every act performed leaves an audit row + event; heartbeat kill
     (stop the container) produces exactly one `foreman_silent` alert.

## 12. Non-goals

- Replacing or rewriting the worker/daemon loops (the foreman is beside
  them, not inside them);
- Watching human-wait age or queue capacity (explicitly declined);
- Merging, approving, acking security, or any §5.3 act;
- Repo code changes by the foreman (self-modification stays a task);
- TUI/web foreman surfaces (read-only TUI untouched; task-68 web UI
  stays blocked on its own container-git issue);
- Replacing the Laya/judge dataset (the foreman's traces are omp traces;
  `factory export laya` unchanged);
- Multi-host foreman (one host, one DB, one foreman).