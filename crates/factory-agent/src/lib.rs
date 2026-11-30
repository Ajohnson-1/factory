//! The agent runtime boundary (review §3: runtime must be replaceable).
//! Orchestration never knows which harness or model backs a role; runtimes
//! execute inside the task's runner container (factory-exec) and only their
//! structured result crosses back. Swapping models, providers, or the whole
//! agent CLI = a new `AgentRuntime` impl plus a new runner image layer.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Planner,
    Implementer,
    CorrectnessReviewer,
    SecurityReviewer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRequest {
    pub task_id: u64,
    pub run_id: String,
    pub role: AgentRole,
    pub repo: String,
    /// Approved-plan binding (impl runs): approval is valid for exactly this
    /// version + hash. `None` for planner/reviewer runs.
    pub plan_version_id: Option<u64>,
    pub plan_hash: Option<String>,
    /// Role/rround constraints the orchestrator imposes (head SHA for review
    /// rounds, scope paths, tier). Agents receive constraints; they never
    /// receive policy authority.
    pub constraints: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentResult {
    pub run_id: String,
    pub status: RunStatus,
    pub output: String,
    /// JSONL trace (prompts, tool calls, outputs, model used), secret-
    /// redacted before it is stored. Raw material for the Laya dataset.
    pub tool_trace_path: String,
    pub artifacts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Completed,
    /// Died without failing the task (restart, kill, timeout) — see 12A.
    Interrupted,
    Failed,
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("launch failed: {0}")]
    Launch(String),
    #[error("result not parseable: {0}")]
    Parse(String),
}

/// The one interface the orchestrator knows about agents. The first
/// implementation is the omp adapter (spawns `omp` in the runner container,
/// translates JSONL output into `AgentResult`); it lands in Milestone 1.
pub trait AgentRuntime {
    fn invoke(&self, req: &AgentRequest) -> Result<AgentResult, RuntimeError>;
}
