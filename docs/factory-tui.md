# factory tui — the live read-only task board

`factory tui` renders the whole task board — the same rows `factory status`
prints — as a live terminal pane with six per-task detail tabs. It is
strictly read-only: the board crate's only store calls are reads (the full
list under [Read-only guarantee](#read-only-guarantee)). No key, no poll
tick, no render path writes anything; actions (approve, escalate, takeover,
…) stay on the CLI verbs — the action bar shows the verbs each task's state
offers, **disabled**, with the reason "actions land in Task 2".

## Launch

```sh
make cli ARGS=tui
```

or, with the `factory` binary and a store path of your choosing:

```sh
factory [--db PATH] tui
```

The store opens through the same path every other command uses (`--db`, then
`$FACTORY_DB`, then the installed locations — WAL + `busy_timeout`), so the
board reads exactly the database the daemon writes.

## What it shows

- **Board pane (40%)** — one row per task, columns `id / repo / state /
  tier / pr / lease`. Missing values render as `-`. The selected row is
  highlighted; state colors come from a single theme module and the state
  name is always rendered as text (color is never the only signal). A
  one-line filter strip at the bottom shows the active filters and the
  visible/total counts.
- **Detail pane (60%)** — six tabs for the selected task:
  1. **Overview** — state, `pre_escalation`, `pre_takeover`, review round,
     tier, PR, approved/pending plan hashes, head + CI rollup, token usage,
     lease (from the board row).
  2. **Events** — the full replay timeline: seq, time, event name (the
     stored snake_case serde `type`), and the event's fields rendered
     generically from the stored JSON.
  3. **Escalation** — the latest stored escalation packet **verbatim**
     (every line exactly as stored, clipped at the edge, no reflow — the
     byte-identical text `factory status` prints) plus the
     `escalations_for` history as `reason: first summary line`.
  4. **Findings** — findings rows (id, class, severity, blocking, file:line,
     rationale head) and the reviewer verdicts.
  5. **Runs** — agent runs (run id, role, status, tokens, started,
     finished); a run still open in the store is marked `LIVE`.
  6. **Plan** — the approved plan the implementer is under (or the pending
     newest, marked `PENDING APPROVAL`): a version/hash/tier/scope header,
     then the body rendered as markdown — headings styled (H1 = the plan's
     short title), bullets, dim code fences.
- **Header** — poll cadence, visible/total task counts, focused pane.
- **Action bar** — the actions the selected task's state offers (design §5
  table), all disabled, plus the reason line and any store error verbatim.
- **Help overlay** (`?`) — the key map, centered over everything.

A store error, if a snapshot ever fails, prints in the action bar verbatim
(the last good rows stay up).

## Keys

| key | action |
|-----|--------|
| `j` / `k` / `↑` / `↓` | move (board) / scroll (detail) one line |
| `g` / `G` | top / bottom of the focused pane |
| `PgUp` / `PgDn` | page the focused pane |
| `Enter` / `Tab` | toggle board ↔ detail focus |
| `1`–`6` | jump to detail tab (focuses detail) |
| `Esc` | close help → clear search → detail back to board |
| `/` | text search (id, repo, state, tier, pr, lease; case-insensitive) |
| `f` | cycle the state filter (None → 14 states → None) |
| `r` | cycle the repo filter (None → sorted repos → None) |
| `?` | toggle the help overlay |
| `q` | quit — in every mode **except** search input, where it types |
| `Ctrl-C` | quit — from **every** mode, search input included (crossterm's raw mode clears ISIG, so the byte arrives as a key, never as SIGINT) |

## Mouse

Mouse capture is enabled at startup and disabled at exit.

| action | effect |
|--------|--------|
| click a board row | select it |
| click a tab | select it (focuses detail) |
| double-click a board row | open the detail pane for that task |
| wheel | scroll the **focused** pane (board or detail) |
| click header / action bar | no-op |

## Refresh

A poll thread reads `Store::all_tasks` plus the selected task's detail
bundle every 500 ms and ships snapshots over an mpsc channel into the UI
loop, so a task landing or transitioning shows up within one poll interval.
`FACTORY_TUI_POLL_MS` overrides the interval in whole milliseconds (an
unparseable value falls back to 500):

```sh
FACTORY_TUI_POLL_MS=250 factory tui
```

## Read-only guarantee

`crates/factory-tui` production code calls only these store READS:

- `all_tasks` (board rows)
- `project`, `replay` (detail projection + event timeline)
- `latest_escalation`, `escalations_for` (the packet + history)
- `findings_all`, `verdicts_for` (findings tab)
- `runs_for`, `unfinished_runs` (runs tab)
- `usage`, `latest_head`, `ci_rollup` (overview)
- `approved_plan_version`, `latest_unapproved_plan` (plan hashes)

No mutator symbol (`create_task`, `record`, `set_pr_url`, `set_tier`,
`approve_plan`, `write_escalation`, …) appears outside `#[cfg(test)]`, and a
`zero_write` test asserts the event count and the projection are unchanged
after a full render/key/mouse loop. The store handle is opened by the CLI
(existing `open_store`) and handed to the crate; the crate never opens a
database itself.
