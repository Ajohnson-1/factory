# factory tui — the live read-only task board

`factory tui` renders the whole task board — the same rows `factory status`
prints — as a live terminal pane. It is strictly read-only: the board crate's
only store call is `Store::all_tasks`. No key, no poll tick, no render path
writes anything; actions (approve, escalate, takeover, …) stay on the CLI
verbs. Detail tabs, mouse support, filters, and the help overlay arrive in
the follow-up task.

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

One board pane, one row per task, columns `id / repo / state / tier / pr /
lease`. Missing values render as `-`. The selected row is highlighted; state
colors come from a single theme module and the state name is always rendered
as text (color is never the only signal). A store error, if a snapshot ever
fails, prints as a one-line strip at the bottom.

## Keys

| key | action            |
|-----|-------------------|
| `j` | down one row      |
| `k` | up one row        |
| `g` | first row         |
| `G` | last row          |
| `q` | quit              |

Nothing else is bound.

## Refresh

A poll thread reads `Store::all_tasks` every 500 ms and ships snapshots over
an mpsc channel into the UI loop, so a task landing or transitioning shows
up within one poll interval. `FACTORY_TUI_POLL_MS` overrides the interval in
whole milliseconds (an unparseable value falls back to 500):

```sh
FACTORY_TUI_POLL_MS=250 factory tui
```

## Read-only guarantee

`crates/factory-tui` production code calls only `Store::all_tasks` (a read).
No mutator symbol (`create_task`, `record`, `set_pr_url`, `set_tier`,
`approve_plan`, `write_escalation`, …) appears outside `#[cfg(test)]`, and a
`zero_write` test asserts the event count and the projection are unchanged
after a full render loop. The store handle is opened by the CLI (existing
`open_store`) and handed to the crate; the crate never opens a database
itself.