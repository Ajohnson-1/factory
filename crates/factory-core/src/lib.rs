//! The deterministic core: events, the task state machine, plan versions,
//! risk tiers, budgets, findings. No IO, no async, no tokio — `cargo test`
//! covers all of it. Everything else in the factory reads or feeds these types.

pub mod agent_readiness;
pub mod budget;
pub mod criterion;
pub mod event;
pub mod finding;
pub mod plan;
pub mod repo;
pub mod requirement;
pub mod state;
pub mod tier;
pub mod trust;
