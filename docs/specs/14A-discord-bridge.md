# 14A — Discord bridge: park notifications + human replies

Status: v1 implemented (2026-12-12, owner-approved plan). Slash
commands (`/status`, `/run`) are explicitly v2 (§7).

## 1. Purpose

When a factory task parks needing a human — an agent question
(`AwaitingAnswer`), a plan approval (`AwaitingPlanApproval`, incl.
scope-drift / protected-path re-parks), an escalation (`Escalated`, all
reasons), or a pending security escalation — the human learns it in
Discord with enough context to decide, and can decide there. The
bridge is an observer of the task lifecycle: a Discord outage must
never affect task parking or daemon ticks.

## 2. Packet production (worker side, `factory-store`)

`record_in` is the single append funnel for every event. After the
projection update, inside the same transaction, it enqueues a packet
row when the transition parks the task:

| Park | Trigger in funnel | Packet body |
|---|---|---|
| `AwaitingAnswer` | `AskPending` entered | placeholder; the flow site that parsed the planner verdict enriches it with the real questions (`enrich_answer_packet`) before the bridge drains |
| `AwaitingPlanApproval` | `PlanGenerated` | plan body from `plan_versions` (truncated) |
| `Escalated` | `Escalated` entered | reason + prompt excerpt |
| security escalation | `raise_security_escalation` insert | trigger + head (+ finding line when bound) |

Scope-drift and protected-path re-parks ride the `PlanGenerated` that
follows them in the same drive (no duplicate packet).

Packets are a stored projection in `notifications` (UNIQUE
`dedup_key` = exactly one thread per episode), **not** new
`TaskEvent` fields: the event log stays the state source of truth and
`factory_core::state::apply` is untouched. Packet text is stored
artifacts only (prompt excerpt, plan body, finding rationale) —
truncated at enqueue; never trace excerpts, never secret values.

## 3. Bridge (outbound)

Separate compose service `factory-discord` (profile `discord`, same
image, `factory discord-bridge` command, host network, shared SQLite
volume). It polls the outbox, posts `embed + buttons` to the repo's
configured channel, opens a public thread per episode, and records
message/thread IDs (`pending → sent`). Failures back off per row; a
repo with no configured channel stays `pending` with a loud log —
there is no fallback channel and no silent drop.

Packet posts are SILENT embeds: no operator mention/ping. A ping shipped
2026-12-16 morning (packets had sat unseen in #factory — tasks 60/61/63/64)
and the owner turned it off the same day; packets are found by checking the
channel, and the bridge logs a loud line per post failure (14A §3 drain).

Packet bodies are decision-first and short (2026-12-16 redesign): the
embed title is the decision (`Approve plan v63? …`, `Ack security? …`,
`Escalated: task 46 — spend gate`, `Answer needed? Task 64: 2
question(s)`), and the description is exactly two blocks —
`**Problem:**` (one or two lines: what blocks and why) and
`**Solution:**` (the available actions and their effects). No prompt
dump, no full plan text, no repeated explainers: plan packets carry the
plan subject, tier, scope patterns and declared protected patterns; the
full plan stays in its row/PR record. Security packets roll triggers up
by class and directory pattern (`protected path
`crates/factory-core/**` ×3 file(s)`) instead of listing every file;
secrets, findings and reviewer escalations stay individual lines.

Packet posts also attach a generated SVG diagram (`diagram.svg`,
referenced from the embed image field): scope-by-area bars for plans,
trigger-class bars for security packets, and option/flow boxes for
escalated and answer packets. The bridge builds the SVG from store
data at post time (plan row, unacked triggers) and uploads it as a
message attachment (hand-rolled multipart, no GitHub credential in the
bridge); a packet without chartable data posts plain as before.

Buttons by kind: plan → Approve/Reject; escalated → Resume/Abandon;
`merge_confirm` → Confirm merge/Resume task/Abandon task; security → Ack;
answer → none (free text in thread). A crash between
post and record can re-post once on restart (Discord has no
idempotency key) — accepted in v1; the duplicate is visible, the
dedup key still bounds it to one extra.

## 4. Answers persist (fix the daemon-mode gap)

The `Answered` event carries only the actor, and the interactive
`factory run` transcript was process-memory only — a daemon-mode
`factory answer` (whose text the CLI ignored) left the re-driven
planner re-asking the same question. `task_answers` now persists
`(question, answer, actor)`; `plan_and_approve` seeds its transcript
from the store on every drive. Discord thread replies write the same
rows, then the `Answered` event.

## 5. Inbound (replies + buttons)

Hand-rolled gateway client (`factory-discord/src/gateway.rs`):
IDENTIFY/RESUME + heartbeat, `MESSAGE_CREATE` + `INTERACTION_CREATE`
only. Requires the privileged MESSAGE_CONTENT intent on the bot app.

Every inbound event must pass `BridgeConfig::authorized`: guild match
AND allowlisted user ID. Unauthorized replies are silently ignored;
unauthorized clicks get an ephemeral refusal. Authorized actions
append through the store's own paths with actor `discord:<user id>`:

| Inbound | Permission | Store effect |
|---|---|---|
| thread reply on `AwaitingAnswer` | `answer` | `record_task_answer` + `Answered` |
| thread reply on a waiting plan (change notes) | `answer` | `ChangesRequested` (§9) |
| Approve button | `approve` | `approve_plan` — only if the click's `plan_version_id` is still latest (stale clicks refused, ephemeral note) |
| Reject button | `approve` | `PlanRejected` (same stale guard) |
| Resume / Abandon | `escalate` | `EscalationResume` / `EscalationAbandon` |
| Open-PR button (ResultsGate park, 15A §5.2) | `escalate` | `PrOpenConfirmed` — the daemon pushes the committed work and opens the PR |
| Ack | `ack` | `ack_security_and_resume` (shared with CLI semantics) |
| `/status` | `status` | none — ephemeral embed |
| `/run` | `run` | `create_task` |

Per-person permission matrix (gap 12): `authorized` is MEMBERSHIP; the
optional `[permissions]` config table is the narrowing on top of it. An
allowlisted user with no entry keeps the full set (byte-compatible with
every pre-matrix config); an entry lists the exact permissions that
user keeps — an empty list keeps none. A refused action gets an
explicit note (ephemeral for interactions, in-thread for replies) and
appends NOTHING: no event, no answer, no task, no resolution change —
a refusal is a note, never an event, exactly like a stale-click
refusal. Only non-members stay silent (unchanged: no probing oracle).
A `[permissions]` key outside the allowlist, or an unknown permission
spelling, fails `BridgeConfig::load` (`BridgeError::Config`): the
bridge refuses to boot rather than run with dead policy. Permissions
are global per person; per-repo/per-task scoping is the named next
step if a second human appears. The CLI half stays audit-only by
design (`factory_store::actor_id` records every human action): a check
inside the CLI binary would be bypassable below the host boundary
(docker.sock = host root), so enforcement lives at the bridge surface
only.

Gateway replays are deduped in-memory (512 ids) and again by store
dedup keys. Thread replies on non-answer episodes get a buttons hint;
replies after resolution get an already-resolved notice. Nothing
appends twice.

## 6. Resolution

When an episode closes — by Discord, by CLI, or by the daemon moving
on — the bridge posts a `✅ Resolved…` message **in the thread**
(owner pick over editing the original), strips the original buttons
(best-effort edit), and marks the row `resolved`. Resolution is
detected by a poll sweep comparing each `sent` row's kind against the
task's current projection (plan rows also compare plan version).

## 7. Security posture

- Dedicated bot; token and config are daemon-side secret files
  (`~/factory-secrets/`, ro-mounted into the sidecar only, §11A §2).
  Never in `repos.toml`, never in task containers; agents receive no
  Discord egress and cannot post as the bridge.
- Allowlist + guild + per-repo channels live in the bridge config.
  Allowlist = membership: an allowlisted reply is privilege-equivalent
  to the CLI verbs. The optional `[permissions]` table narrows that
  equivalence per person (§5): status/run/answer/approve/escalate/ack;
  absent entry = full set, so every pre-matrix config behaves
  identically. Both stay daemon-side secret files — the authorization
  data never moves into `repos.toml` or agent reach (§11A §2). Config
  is read once at boot: a permission edit needs a sidecar restart
  (`docker compose --profile discord up -d factory-discord`).
- The bridge never writes task state directly: all writes are store
  events through the same append paths as the CLI; `state::apply`
  remains the only transition function.

## 8. Prerequisites (operator, one-time)

1. Create the dedicated Discord bot application; enable MESSAGE
   CONTENT intent.
2. Invite with View Channel / Send Messages / Embed Links / Create
   Public Threads / Manage Messages in each target channel.
3. `~/factory-secrets/discord_bot_token` (token only) and
   `~/factory-secrets/discord-bridge.toml` (from
   `config/discord-bridge.example.toml`), both chmod 600.
4. `docker compose --profile discord up -d factory-discord` (after
   `make image`), then `make daemon-logs`-style check of
   `docker compose logs factory-discord`.

## 9. v2 — slash commands + daemon-driven planning (implemented 2026-12-13)

Owner decision: resumable daemon planning, human channel = the existing
park threads.

- **Slash commands** (guild-scoped, registered at bridge boot with a
  bounded retry): `/status` answers ephemerally with the open-task board
  (id · repo · state · PR link, capped); `/run` takes `prompt` + `repo`
  (choices from the registry) and creates the task — the confirmation is
  ephemeral. Same guild+allowlist gate as every other inbound; strangers
  get an ephemeral refusal.
- **Daemon planning drive** (`TaskAction::Plan`): `Received`/`Planning`
  rows are the daemon's kickoff — one `planner_once` cycle per drive,
  parked on its outcome (`AskPending` / `PlanGenerated` + plan version).
  The human event that returns the row to `Planning` (`Answered`,
  `ChangesRequested`) makes the next tick run the next cycle: the planner
  never blocks on a human, the state machine does. Planner cycles are
  capped per episode (`MAX_PLAN_CYCLES * 2`); exhaustion is a budget
  failure routed to `Escalated` by `apply`. Each human `EscalationResume`
  grants the row a fresh budget — the all-time cap this replaced froze
  the attempt counter at the cap (the cap check precedes the launch, so
  a resumed row never created the run rows that advance it) and the
  deduped budget event never re-escalated, livelocking resumed rows in
  `Planning` (task 43, 2026-12-18).
- **Change notes**: while a plan waits, a thread reply IS the change
  request — `ChangesRequested` now carries `notes` (serde-defaulted so
  pre-v2 rows replay); the re-plan prompt carries them. Approve/Reject
  stay on the buttons.
- **Interactive/daemon mutual exclusion**: `factory run` claims the task
  lease (`cli:<actor>`, TTL 300 s, heartbeated while it drives) so the
  daemon's planning arm skips leased rows; a crashed run's lease expires
  and the daemon takes over — the resumable-planning promise.
- `planner_once` is the single launch+parse implementation; the
  interactive loop and the daemon drive both consume it, so the two
  halves cannot drift.
- **v2.1 — aggregated security packets**: a scan raises one escalation
  row per trigger, but a human gets ONE message per (task, head):
  `Store::notify_security_scan` (called once after each scan loop, review
  consolidation and the pre-push gate) builds a packet listing every
  unacked trigger, what each trigger class means, the task prompt, and
  the ack paths (Ack button, thread reply `ack`, `factory ack <task>`).
  Re-scanning the same head refreshes the pending packet in place; a
  fully-acked head retires an unposted packet instead of posting it
  late. `escalated` packets carry the prompt and the human verbs.

  Related (2026-12-16): a `SecurityFinding` escalation posts ONE packet
  total — the aggregated security packet is the ack surface, and the
  store funnel suppresses the generic `escalated` packet for that reason
  while a security packet is live (`pending`/`sent`); `notify_security_scan`
  additionally retires any still-pending escalated packet, so the rule
  holds in either enqueue order. Other escalation reasons keep their
  packet, as does a `SecurityFinding` whose security packet already
  resolved (acked). Before this, every security episode posted two
  threads for one decision (task 45: messages `1582598710079000597` +
  `1582598712394522685`).

## 10. Non-goals

Agent-posted Discord messages; editing the original notification in
place at resolution; generating fresh screenshots/renders at park
time (packets link the PR and reuse its §9 imagery line); posting
`Merged`/`AwaitingMerge` notices.
