//! Foreman service (docs/specs/15A) — P0: watch-only.
//!
//! The watcher loop (15A §3.2) ticks every poll period: heartbeat write,
//! pause flag read (carried for status output and future act gating —
//! P0 has no acts), and the `parked` + `stalled` trigger sweeps (15A §4)
//! into deduped `foreman_observations`. No diagnosis, no acts, no
//! notifications — those are P1+ (plans/foreman-plan-2026-12-18.md).
//!
//! The foreman is beside the daemon, not inside it (15A §12): it holds no
//! task leases, never writes task projections, and mutates only its own
//! tables — the task event log stays the single history of what happened
//! to a task (15A §8).

pub mod watcher;