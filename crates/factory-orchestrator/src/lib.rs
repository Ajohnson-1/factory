//! The worker that owns the workflow (review §6): **the orchestrator owns the
//! workflow; agents perform work within it.** Agents never decide their own
//! permissions, budgets, approval status, or whether they may proceed — that
//! is deterministic code, here.
//!
//! Wired in Milestone 2. Semantics pinned in docs/specs/12A:
//! - loop: claim a task by lease → append event + apply projection in one
//!   transaction → dispatch side effect (spawn run, worktree, PR, CI poll,
//!   reviewer dispatch) → heartbeat.
//! - crash recovery: on start, find expired leases, record `LeaseExpired`,
//!   re-derive state from the event log, resume the same step.
//! - `factory stop`: graceful = stop dispatching, let runs finish within a
//!   grace window, then signal runs, record `AgentRunInterrupted`, park
//!   tasks; `--force` = signal now, same bookkeeping. Tasks park; they do
//!   not fail.
//! - budgets checked on every usage-bearing event; exhaustion spends the
//!   reserved cleanup budget to post the escalation summary, never more.

pub mod flow;
pub mod review;
pub mod worker;

/// The crate-root surfaces: every caller that ends a task's right to its
/// minted launch credential — flow returns, worker recovery/stop, review
/// merge — goes through `revoke_task_tokens` (docs/specs/11A §5);
/// `effective_spec` is the status preview of the launch shape (11A §8).
pub use flow::{effective_spec, revoke_task_tokens};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Execution lease: one worker owns a task's dispatch at a time; expiry (not
/// process death) is the recovery signal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub owner: String,
    pub expires_at: DateTime<Utc>,
}
