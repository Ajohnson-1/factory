//! SQLite persistence (wired in Milestone 2). The contract is pinned now so
//! the schema review happens once:
//!
//! - `task_events` is APPEND-ONLY, `UNIQUE(dedup_key)` — duplicate external
//!   observations (webhook redeliveries, retried pollers) die at insert, not
//!   at handling time.
//! - The projection update (`factory_core::state::apply`) runs in the SAME
//!   transaction as the event append.
//! - `tasks.lease_owner` / `tasks.lease_expires_at` implement the execution
//!   lease: claim is `UPDATE tasks SET ... WHERE id = ? AND (lease_owner IS
//!   NULL OR lease_expires_at < now)`, one statement, no lock file.
//! - Agent run records carry `attempt`; `AgentRunInterrupted` vs
//!   `AgentRunFailed` are distinct rows — recovery re-attempts, failure
//!   classifies.
//! - `agent_runs.trace_path` points at JSONL traces with secrets redacted
//!   before insert; retention per docs/specs/11A.
//! - Full-text artifacts (plan bodies, escalation summaries) are rows beside
//!   the events, never only on the branch.

/// Schema contract (applied with migrations in M2).
pub const DDL_TASK_EVENTS: &str = "
CREATE TABLE IF NOT EXISTS task_events (
    seq        INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id    INTEGER NOT NULL,
    dedup_key  TEXT    NOT NULL UNIQUE,
    at         TEXT    NOT NULL,
    event      TEXT    NOT NULL
);";
