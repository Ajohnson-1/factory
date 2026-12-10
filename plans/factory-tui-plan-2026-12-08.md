# Factory TUI — design and build plan (2026-12-08)

Operator ask: a terminal interface over the factory that shows what is happening
live, can be navigated by keyboard and mouse, and lets a human read and resolve
escalations (approve plans, resume/abandon escalations, ack security findings,
reclassify review findings). This doc is the authoritative design; Task 1 and
Task 2 below are the build order. **The plan body each task's planner emits must
be self-contained for an implementer who cannot see this file** — implementer
worktrees are cut from `origin/master`, where this doc is not (yet) pushed.

## 1. Goals / non-goals

Goals (v1):
- Live task board: every task, its state, tier, lease, PR — updating without
  restart.
- Per-task detail: event timeline, the stored escalation packet (the exact
  markdown `factory status` prints), findings + reviewer verdicts, agent runs,
  token usage, CI rollup at head.
- The human decision verbs, each behind a confirmation: approve plan,
  resume/abandon escalation, ack security escalations, record an answer,
  reclassify a finding false-positive.

Non-goals (v1): submitting tasks, deploy control, trace tailing, editing plan
bodies, takeover/resume-takeover verbs, multi-DB views. These are listed so the
planner does not grow them; they may become Task 3+ later.

## 2. Hard constraints (registry + repo rules — do not fight these)

1. **One binary, one subcommand.** `Makefile`, `Dockerfile`, and `compose.yaml`
   are protected paths in the factory registry entry — a task may NOT add a
   `make tui` target or a second binary. The TUI ships inside the existing
   `factory` binary as `factory tui`, launched through the existing
   `make cli` target (`make cli ARGS=tui`): `docker compose run` allocates a
   TTY and the one-shot CLI already carries the daemon's identical mounts
   (the `factory-home` volume holds the SQLite store; traces dir included).
2. **Writable surfaces.** `crates/factory-cli/**` and new crates are NOT
   protected (the protected list covers `factory-core`, `factory-orchestrator`,
   `factory-store`, `factory-exec`, `factory-verify`, `factory-git`,
   `factory-github`, `factory-agent`, plus policy files). The task adds
   `crates/factory-tui`, wires the subcommand in `factory-cli`, and touches the
   workspace `Cargo.toml` + `Cargo.lock`. Nothing else.
3. **No new services, no IPC.** `factory-orchestrator` is protected; the TUI is
   a pure client that POLLS the WAL store. `Store::open` is the same path
   `factory status` uses (WAL + `busy_timeout=5000`; concurrent readers are the
   designed case). No watcher socket, no daemon change, no new container.
4. **Writes are events, nothing else.** Every TUI action calls an EXISTING
   store mutator that appends a `TaskEvent` and transitions via
   `factory_core::state::apply` (AGENTS.md non-negotiable #2). The TUI must
   never write a table directly, never invent an event, and never duplicate a
   dedup key shape — each action mirrors its CLI twin exactly (table in §5).
5. **Dependencies.** `ratatui` + `crossterm` from crates.io: the factory repo
   entry declares `registries = ["crates.io", "static.crates.io"]`, so the
   task container's egress already allows the fetch — no registry/policy
   change. Pin exact versions in the workspace `Cargo.toml`; the shared cargo
   registry cache makes the first fetch one-time.

## 3. Architecture

```mermaid
flowchart LR
  subgraph host [host docker]
    D[factory daemon<br/>event producer] -->|append events| S[(factory.sqlite3<br/>WAL)]
    T[factory tui<br/>poll thread 500ms] -->|reads: all_tasks / project / replay / ...| S
    T -->|confirmed actions: approve_plan / record / ack / reclassify| S
  end
  H[human terminal] -->|make cli ARGS=tui| T
```

- `Store` is `Arc<Mutex<Connection>>` and `Clone` + `Send`: the poll thread
  holds a clone; results travel over `std::sync::mpsc` into the UI loop, which
  selects on crossterm events (keyboard + mouse) and the poll channel.
- Poll interval: 500 ms default, env `FACTORY_TUI_POLL_MS` to override. A
  read never holds a transaction across a render; writer bursts are covered by
  `busy_timeout`.
- Rendering: ratatui with `Terminal::autoresize`; colors per state via one
  theme module (Merged green, Escalated warning, Rejected/Cancelled muted,
  active states accent) — no color-only semantics (state name always text).

Layout (ratatui, one screen):

```
┌ factory tui ─ poll 500ms ─────────────────────────── ? help ┐
│ BOARD (40%)                 │ DETAIL (60%)                  │
│ id repo state tier pr lease │ [1 Overview][2 Events]        │
│ 17 disc Check&Tier2 #37 2m  │ [3 Escalation][4 Findings]    │
│ ...                        │ [5 Runs]                       │
│ f:state r:repo /:search    │ ...selected task...            │
├─────────────────────────────────────────────────────────────┤
│ actions: a approve · r resume · x abandon · k ack · n next  │
│ result line (store errors verbatim, never swallowed)        │
└─────────────────────────────────────────────────────────────┘
```

Keys: `j/k`/arrows/`PgUp/PgDn`/`g/G` move; `Enter` focus detail; `Esc` back;
`1-5` jump tabs; `f` cycle state filter, `r` cycle repo filter, `/` text
search; `?` help overlay; `q` quit. Mouse: click selects row/tab/button,
double-click opens detail, wheel scrolls the focused pane (crossterm mouse
capture; `q` always works).

Detail tabs and their store sources (all existing APIs):
1. **Overview** — `project` (state, `pre_escalation`, `pre_takeover`, review
   round), tier, PR url, approved/latest plan hash (`approved_plan_version`,
   `latest_unapproved_plan`), `usage` tokens, `latest_head` + `ci_rollup`,
   lease owner/expiry from the board row.
2. **Events** — `replay` timeline: seq, time, event name, salient fields.
3. **Escalation** — `latest_escalation` rendered verbatim (word-wrapped),
   plus `escalations_for` history lines. This is the packet the operator reads
   to decide; it must match `factory status` output exactly (same stored text).
4. **Findings** — `findings_all` rows (id, class, blocking, body head) and
   `verdicts_for` (reviewer, sha, ok).
5. **Runs** — `runs_for` (run id, role, status, tokens, started/finished);
   `unfinished_runs` marked live.

## 4. Task 1 — read-only TUI (first PR)

Scope (the ONLY paths this task may touch):
- `crates/factory-tui/**` (new crate: app state, poll thread, input, render)
- `crates/factory-cli/src/main.rs` + `crates/factory-cli/Cargo.toml`
  (the `tui` subcommand; dispatch calls into the new crate)
- workspace `Cargo.toml` (member + `ratatui`/`crossterm` workspace deps) and
  `Cargo.lock`
- `docs/factory-tui.md` (short: launch, keys, mouse, tabs)

Deliverables: board + all five detail tabs + filters + help overlay + mouse +
poll loop. **Zero writes**: no mutator call exists anywhere in the crate.

Acceptance criteria:
1. `make cli ARGS=tui` against the live DB shows the real board (every task,
   state, tier, lease, PR) and updates within one poll interval of an event
   landing (test: seed via a second `Store` handle, `record` an event, assert
   the projection refreshes).
2. Selecting an `Escalated` task (e.g. task 4) shows its stored
   `pr_closed_unmerged` packet verbatim in the Escalation tab — byte-identical
   to the `latest_escalation` row, same text `factory status` prints.
3. Zero writes: a test runs the full render/input loop against a temp-store
   fixture and asserts the event count and projection are unchanged; no
   mutator symbol appears in the crate (reviewer-checkable).
4. Legality groundwork: the action bar exists but renders every action
   disabled with the reason "actions land in Task 2" — the state→action
   mapping function (pure, table-driven) is implemented and unit-tested here
   so Task 2 only wires it.
5. `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D
   warnings`, `cargo test --workspace --all-targets` all pass in-container.
6. `git diff --stat` touches only the scope paths above.

## 5. Task 2 — actions (second PR, after Task 1 merges)

Action legality (pure function `allowed(state, ctx) -> Vec<Action>`, derived
from the projection — never from strings; table-driven test covers EVERY
`TaskState` variant):

| state | actions |
|---|---|
| `AwaitingPlanApproval` | approve |
| `Escalated` | resume, abandon, ack (ack offered always; it prints "acked 0" when nothing pending, mirroring `cmd_ack`) |
| `AwaitingAnswer` | answer |
| any state with findings | finding false-positive (per selected findings row) |

Write paths — each mirrors its CLI twin's event AND dedup shape exactly:

| action | store call | CLI twin |
|---|---|---|
| approve | `approve_plan(task, "human")` (binds latest plan hash; keyed `plan_approved:{task}:{version}`) | `factory approve` |
| resume | `record(task, EscalationResume, "escalate:{task}:{ts}")` | `factory escalate` |
| abandon | `record(task, EscalationAbandon, "escalate:{task}:{ts}")` | `factory escalate --abandon` |
| ack | `ack_security_escalations(task, "human")` + the conditional resume append + ANOMALY print path, ported from `cmd_ack` verbatim in behavior | `factory ack` |
| answer | `record(task, Answered, "answer:{task}:{ts}")` | `factory answer` |
| finding false-positive | `reclassify_finding(id, FindingClass::FalsePositive, "human")` | `factory finding` |

Every action opens a confirmation dialog naming task id + verb; `n`/`Esc`
aborts with NO event appended. Results and `StoreError` texts print verbatim in
the result line; a rejected transition (ANOMALY) is shown, never swallowed.

Acceptance criteria:
1. Confirmation gating: a test drives `n` on every action and asserts zero
   events appended; drives `y` and asserts the exact event + dedup key shape
   (table-driven over the six actions).
2. approve on an `AwaitingPlanApproval` fixture binds the latest plan hash and
   the board shows `Approved`.
3. resume/abandon on an `Escalated` fixture append `EscalationResume` /
   `EscalationAbandon`; projection returns to `pre_escalation` / `Rejected`.
4. ack behavior matches `cmd_ack` including the resume-after-ack and the
   ANOMALY path (a fixture where the resume is rejected shows the anomaly line
   and keeps the row `Escalated`).
5. finding false-positive reclassifies; the row stops blocking.
6. Illegal actions are unselectable: rendered disabled, keypress is a no-op;
   the legality table test covers every `TaskState` variant.
7. fmt/clippy/test green in-container; `git diff --stat` touches only scope.

## 6. Test strategy (both tasks)

- Store fixtures: `Store::open` on a temp path (the store creates its own
  schema), seeded with `create_task` + `record` + `insert_plan_version` +
  `write_escalation` — no docker, no daemon, deterministic.
- Rendering: ratatui `TestBackend` — assert buffer contents for board rows,
  each tab, filters, help overlay, confirmation dialog (no TTY needed).
- The poll/projection refresh test uses two `Store` handles (writer + reader)
  against one temp file to prove the WAL read path live-updates.
- No test may touch the production DB or require a network.

## 7. Risks

- **Budget**: tasks 12/14 died on token caps with wide scope. The split keeps
  each task small; the drift sensor's scope-discipline block rides the
  implementer prompt automatically, and the declared scope paths above are the
  mechanical gate's reference.
- **ratatui API churn**: pin exact versions; `TestBackend` isolates render
  tests from terminal variance.
- **Store contention**: 500 ms reads + WAL are cheap; the TUI never holds a
  transaction across a render; `busy_timeout=5000` covers writer bursts.
- **Write safety**: the TUI writes only through `Store` mutators that append
  events and apply `factory_core::state::apply` — direct table writes are
  structurally impossible through the public API, and dedup keys mirror the
  CLI so a CLI/TUI race appends at most one event.
- **TTY**: `make cli` is the documented launch; without a TTY crossterm fails
  loudly at startup (never a silent fallback).

## 8. Rollout

1. Task 1 PR → checks + review → owner merges (factory master merges are
   owner-gated; the daemon never self-merges).
2. `make image` picks up the new subcommand; launch `make cli ARGS=tui`.
3. Task 2 submitted after Task 1 is on `origin/master` (worktrees cut from
   there; parallel tasks would conflict on the same files).
4. Later, optional and human-only (Makefile is protected from tasks): a
   `make tui` one-word alias for `make cli ARGS=tui`.

## 9. Execution log (2026-12-08)

- **Task 18** (first submission): the planner burned its full 1800 s cap
  exploring — it tried fetching docs.rs (blocked by design; the task network
  is github-only) and hung network probes instead of emitting a verdict. No
  plan row; cancelled (terminal).
- **Task 19** (second submission): plan v1 approved (Tier2, hash
  `b4223eb9…`, scope clean). The implementer then exhausted the token budget
  inside its single 30-minute run: 62.5M tokens used (the Tier2 cap is 10M;
  caps are checked at run boundaries, so one run can overshoot). Trace shape:
  96 `cargo check` cycles, 39 failed compiles, and every error at just two
  fixture-code locations — `insert_plan_version` given `&str` where the
  signature wants `String` (lib.rs:211, 23×) and a partial move of
  `snap.detail` in a test assertion (lib.rs:330, 17×+). The model diagnosed
  the correct fixes in-trace (`.to_string()`, `.as_ref()`) and still did not
  converge. Abandoned (Rejected).
- **Lessons applied to the resubmission:**
  1. Split Task 1: **1a** = crate skeleton + `tui` subcommand + poll thread +
     board pane + basic keys; **1b** = five detail tabs + mouse + filters +
     help overlay + the legality function. Smaller runs fit the 1800 s window
     with margin, and one stuck run cannot sink the whole feature.
  2. Fixture minimalism: tests seed with `create_task` + `record` (+
     `write_escalation` for the packet test) only — never
     `insert_plan_version`; the acceptance criteria do not need it.
  3. Anti-loop rule carried in the task prompt: `cargo check -p factory-tui`
     after each file; if the same error appears twice at the same location,
     change the approach instead of re-checking; at most three check cycles
     per error; simplify types instead of thrashing.
- **Task 20** (third submission, the 1a split): the planner produced a
  verdict but its LAST `json` fence was malformed — the strict parser
  (`extract_verdict_json`, factory-agent) takes the last fence only and a
  malformed one is a hard Parse error: "trailing characters at line 2
  column 1" (duplicate fences / content after the verdict). Run aborted,
  row cancelled. Countermeasure carried in the task prompt: verdict-hygiene
  rules — exactly one fence, last thing in the message, no example fences,
  compact summary (< 6000 chars) with escaped newlines.
- **Task 21** (1a, fourth submission): flow aborted before the planner
  launched — egress arming failed: `resolve egress github.com:443: failed to
  lookup address information`. Host-side cause: `/etc/resolv.conf` was a
  0-byte file (mtime 23:36; systemd-resolved inactive, no resolvconf backup).
  Nothing on the factory side mounts the host `/etc` (daemon and task
  containers bind only their own paths), so this is a host/LXC event, not a
  sandbox leak. Repair: restored the file through a root container
  (`nameserver 192.168.0.1`, `1.1.1.1`, `timeout:2 attempts:2`) — DNS
  verified (`getent hosts github.com`). Row cancelled and resubmitted. If the
  truncation recurs, the durable fix is host-side (PVE), not in this guest.
- **Task 22** (1a, fifth submission): the planner container died in 6 s —
  `ENOSPC: no space left on device` while the omp binary extracted its native
  addon. Host root was **100% full** (71M free of 48G). Reclaimed ~16GB of
  rebuildable cargo build-cache volumes (`factory-discordmod-target` 10.2G,
  `factory-cargo-target` 2.9G, `factory-factory-target` 2.6G) + build cache;
  the production DB volume (`factory_factory-home`) and the crate-registry
  caches were NOT touched. Disk back to 65%. Next task builds pay a one-time
  full dependency compile. Row cancelled and resubmitted. Follow-up for the
  owner: two 9-day-old `discordmod-rust-gate` containers hold a 6.8G
  `discordmod-test-target` volume — reclaimable once those test containers
  are gone.
- **Task 23** (1a, sixth submission — SUCCESS): plan approved (Tier2,
  `e9036bb1…`), implementer converged in one run, PR [#20](https://github.com/Ajohnson-1/factory/pull/20)
  opened with CI green. Then the budget gate bit: the implementer's single
  run used 14.97M tokens (cold-cache dependency build) vs the 10M Tier2 cap
  → `BudgetExhausted` → `Escalated` before reviewers ran. Owner merged the
  PR; the factory-repo merge guard parked the row a second time (owner-gated
  master: first observe parks, resume applies the closeout — the two-step
  documented in review.rs). Second resume applied `merged_closeout` →
  `Merged`. Hard budget caps were removed owner-directive afterwards
  (commit `ceab896028`): usage is now a tracked metric only; the caps stay
  wired and dormant as the restore point.