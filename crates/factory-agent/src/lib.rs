//! The agent runtime boundary (review §3: runtime must be replaceable).
//! Orchestration never knows which harness or model backs a role; runtimes
//! execute inside the task's runner container (factory-exec) and only their
//! structured result crosses back. Swapping models, providers, or the whole
//! agent CLI = a new `AgentRuntime` impl plus a new runner image layer.
//!
//! The M1 runtime is `OmpAdapter`: it turns an `OmpLaunch` recipe (owned by
//! the flow — auth mounts and cache envs are launch inputs, never adapter
//! policy) into a `factory-exec` `TaskSpec`, runs `omp` headless in JSON
//! mode inside the runner container, and gates the run on the event stream
//! (`parse_run_output`: last assistant `message_end`, `stopReason=stop`
//! required) before scraping the structured verdict out of that final
//! text. Spec assembly, argv, and the whole output-parse pipeline are pure
//! functions so they are testable without docker, from captured streams.

use factory_core::criterion::CriterionCheck;
use factory_core::finding::{Finding, FindingClass, Severity};
use factory_core::requirement::{valid_req_id, RequirementRow};
use factory_exec::{
    CacheVolume, DockerSandbox, EgressDest, ExecError, Mount, NetworkPolicy, TaskSpec,
};
use factory_store::redaction::redact;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub mod pr_agent;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Planner,
    Implementer,
    CorrectnessReviewer,
    SecurityReviewer,
    MaintainabilityReviewer,
    /// Black-box user-testing validator (P1.3 slice): builds the app at the
    /// frozen head SHA, starts it, and drives its real interface WITHOUT
    /// reading source, checking behavior against the plan's acceptance
    /// criteria. Registry opt-in per repo (`config/repos.toml` `reviewers`);
    /// discordmod first.
    UserTester,
}

impl AgentRole {
    /// Wire names are registry values (`config/repos.toml` `reviewers`
    /// list, 8A §6); unknown names resolve to `None` — the registry
    /// loader rejects them there, not the runtime.
    pub fn from_name(name: &str) -> Option<AgentRole> {
        match name {
            "planner" => Some(AgentRole::Planner),
            "implementer" => Some(AgentRole::Implementer),
            "correctness" => Some(AgentRole::CorrectnessReviewer),
            "security" => Some(AgentRole::SecurityReviewer),
            "maintainability" => Some(AgentRole::MaintainabilityReviewer),
            "user-testing" => Some(AgentRole::UserTester),
            _ => None,
        }
    }

    /// Role prompt file in `prompts/` (repo-owned, versioned artifacts).
    pub fn prompt_file(self) -> &'static str {
        match self {
            AgentRole::Planner => "planner.md",
            AgentRole::Implementer => "implementer.md",
            AgentRole::CorrectnessReviewer => "correctness.md",
            AgentRole::SecurityReviewer => "security.md",
            AgentRole::MaintainabilityReviewer => "maintainability.md",
            AgentRole::UserTester => "user-testing.md",
        }
    }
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
    /// Run accounting scraped from the same event stream the trace is
    /// built from; feeds the store's budget checks (12A §10).
    pub usage: RunUsage,
}

/// Per-run accounting (12A §10): model tokens and tool-call count,
/// extracted from the omp JSONL stream — never by re-running the agent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunUsage {
    pub tokens: u64,
    pub tool_calls: u64,
}

/// Sums run usage out of an omp `--mode json` stdout stream. Tokens come
/// from `usage.totalTokens` on any event carrying a `usage` object (omp
/// nests it inside `message` on `message_end` events), falling back to
/// `usage.input + usage.output + usage.cacheRead + usage.cacheWrite`
/// when the total is absent. Tool calls count `tool_execution_start`
/// events; a stream that only carries `tool_execution_end` counts those
/// instead (one per call — never both, or every call double-counts).
/// Unparseable lines are skipped and missing usage yields zeros: a run
/// is never failed over accounting.
pub fn extract_run_usage(stdout_jsonl: &str) -> RunUsage {
    let mut usage = RunUsage::default();
    let mut starts: u64 = 0;
    let mut ends: u64 = 0;
    for line in stdout_jsonl.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let event_usage = event
            .get("usage")
            .or_else(|| event.get("message").and_then(|m| m.get("usage")));
        if let Some(u) = event_usage {
            usage.tokens += match u.get("totalTokens").and_then(Value::as_u64) {
                Some(total) => total,
                None => ["input", "output", "cacheRead", "cacheWrite"]
                    .iter()
                    .map(|k| u.get(*k).and_then(Value::as_u64).unwrap_or(0))
                    .sum(),
            };
        }
        match event["type"].as_str() {
            Some("tool_execution_start") => starts += 1,
            Some("tool_execution_end") => ends += 1,
            _ => {}
        }
    }
    usage.tool_calls = if starts > 0 { starts } else { ends };
    usage
}

/// One tool call actually executed in a run, scraped from the omp JSONL
/// trace (P2 of the modulation plan: the evidence gate reads THIS, never
/// the verdict's self-report). `name` is the wire `toolName`; `command`
/// is `args.command` for the shell tools (`bash`/`sh`); `path` is
/// `args.path` for the file tools that carry one (`read`, `write`,
/// `grep`, `glob`, `find`). The stream schema is verified against the
/// shipped binary and pinned by `scripts/check_process.py` (G8):
/// `tool_execution_start {type, toolCallId, toolName, args, intent?}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub name: String,
    pub command: Option<String>,
    pub path: Option<String>,
}

/// The tools that EXECUTE something (the reviewer gate's verification
/// evidence: a runtime/semantic defect claim with no executed call is
/// unverified — static reads do not verify runtime behavior). `eval`
/// executes code too; its args carry no `command`, so it contributes a
/// name-only call. The vocabulary is the G8-pinned omp tool registry
/// (`scripts/check_process.py` `KNOWN_TOOLS`: `bash`/`eval`, no `sh`) —
/// adding a name is a deliberate act with a diff trail, never a quiet fix.
pub const EXEC_TOOLS: &[&str] = &["bash", "eval"];

/// Scrape the tool calls out of a trace file's text (`write_trace`'s
/// output: optional `# omp session` header + the JSONL stream + the
/// `--- stderr ---` separator + stderr). Parsing discipline mirrors
/// `scripts/check_process.py` (G8): split at the separator, skip the
/// header and every unparseable line (redaction substitutes
/// `[redacted:name]` but keeps JSON valid; a stderr line that happens to
/// parse is inert without a `tool_execution_start` type). Only
/// `tool_execution_start` events count — an event that fired IS an
/// execution; `tool_execution_end`/`update` add nothing the gate needs.
pub fn extract_tool_calls(trace: &str) -> Vec<ToolCall> {
    let stream = trace
        .split_once("\n--- stderr ---\n")
        .map(|(head, _)| head)
        .unwrap_or(trace);
    let mut out = Vec::new();
    for line in stream.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if event["type"].as_str() != Some("tool_execution_start") {
            continue;
        }
        let Some(name) = event["toolName"].as_str() else {
            continue;
        };
        let args = event.get("args");
        let command = args
            .and_then(|a| a.get("command"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let path = args
            .and_then(|a| a.get("path"))
            .and_then(Value::as_str)
            .map(str::to_string);
        out.push(ToolCall {
            name: name.to_string(),
            command,
            path,
        });
    }
    out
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

/// Launch recipe for one agent run, owned by the flow: recon decides which
/// auth mounts and cache volumes a role gets, the adapter only consumes
/// them. Nothing here bakes in launch policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmpLaunch {
    pub runner_image: String,
    /// Mounted at `/work`; read-only for the planner (no branch exists yet),
    /// writable for the implementer's worktree.
    pub worktree: PathBuf,
    pub worktree_readonly: bool,
    /// Auth files etc. (host→container paths), decided by recon.
    pub mounts: Vec<Mount>,
    pub env_assignments: Vec<(String, String)>,
    pub cache_volumes: Vec<CacheVolume>,
    /// M1: bridge egress for every role; the GithubOnly firewall is M4.
    pub network: NetworkPolicy,
    /// Egress destinations beyond `factory_exec::BASELINE_EGRESS` (11A §2
    /// Network row, M4): orchestrator-set from the registry `registries` /
    /// `egress_allow` lists and the daemon-config model endpoint — never
    /// agent-chosen. `build_spec` passes the list through untouched; the
    /// launch gate (`spec_violations`) judges it at run time.
    pub egress: Vec<EgressDest>,
    /// Progressive tool disclosure (gap 7): the flow-staged catalog —
    /// the staged-MCP tool list + on-demand protocol block injected
    /// above the role prompt by [`run_role`]. `Some` ALSO pins the
    /// `--config` overlay in [`build_spec`] (atomic pair: the block,
    /// the flag, and the staged file are all-or-nothing); `None` keeps
    /// the launch byte-identical to the pre-disclosure baseline.
    pub tool_disclosure: Option<String>,
    /// `factory-task<id>-<role>-<seq>`; doubles as the trace file stem.
    pub container_name: String,
    /// Ordered model failover chain (gap P1.1): the flow resolves it
    /// from the registry `[repos.models]` table; the adapter only
    /// consumes. First element is the primary; empty = host default
    /// (no `--model` flag, exactly today's behavior).
    pub models: Vec<String>,
}

/// The omp headless argv, recon-verified (exit 0) inside
/// `factory-runner-rust:local` — the image ENTRYPOINT is `["omp"]` and
/// flags go directly. `-p` processes the prompt and exits; `--mode json`
/// emits the event stream (usage, `stopReason`) that doubles as the trace
/// format and the run gate; `--no-session` keeps runs ephemeral (omp then
/// writes nothing under `/work`); `--auto-approve` skips tool approval
/// prompts (no human watches the run); `--cwd /work` pins the repo mount;
/// `--offline` restricts omp auxiliary services to the active provider
/// (safe default, not a firewall); `--no-rules`, `--no-context-files`,
/// `--no-extensions`, `--no-skills`, `--no-lsp` pin the run to this
/// prompt + tools only — no host or repo settings can steer a role.
/// The `--no-skills` pin STAYS with the staged `/skills` mount class
/// (P3.10): the curated packages ride as prompt-referenced
/// read-on-demand material (the orchestrator's catalog block lists
/// them), never as harness-discovered skills — `/skills` sits outside
/// every omp discovery root (the `/work` walk-up dirs, the `/tmp` HOME,
/// the `/agent` agentDir), so no repo or host skill directory can join
/// the set, and the bind is read-only, so the staged set cannot be
/// rewritten for the next run. `--max-time` caps session wall time;
/// `--config <path>` (only when the flow staged the tool-disclosure
/// overlay — gap 7) loads the pinned stance on top of the agent config.
/// The prompt is the trailing positional and needs no `--` separator
/// (verified). This function is the single source for the argv shape;
/// `build_spec` and the parsers must not depend on its specifics.
pub fn omp_argv(
    prompt: &str,
    timeout_secs: u64,
    model: Option<&str>,
    overlay: Option<&str>,
) -> Vec<String> {
    let mut argv: Vec<String> = vec![
        "omp".into(),
        "-p".into(),
        "--mode".into(),
        "json".into(),
        "--no-session".into(),
        "--cwd".into(),
        "/work".into(),
        "--auto-approve".into(),
        "--offline".into(),
        "--no-rules".into(),
        "--no-context-files".into(),
        "--no-extensions".into(),
        "--no-skills".into(),
        "--no-lsp".into(),
    ];
    // The pinned model (gap P1.1): the single-arg `--model=<value>` form
    // (verified against omp v19.0.1), so a registry value beginning with
    // `-` can never be parsed as a separate flag. After the fixed flag
    // block, before the --max-time/prompt positionals. `None` = the host
    // default: no flag at all, byte-identical to the pre-models shape.
    if let Some(model) = model {
        argv.push(format!("--model={model}"));
    }
    argv.push("--max-time".into());
    argv.push(timeout_secs.to_string());
    // The disclosure overlay (gap 7) rides after --max-time and before
    // the trailing prompt positional, and ONLY when the flow staged the
    // pinned stance (`OmpLaunch.tool_disclosure` is the atomic pair's
    // other half — see `build_spec`): absent = baseline argv, byte-
    // identical to the pre-disclosure shape.
    if let Some(path) = overlay {
        argv.push("--config".into());
        argv.push(path.into());
    }
    argv.push(prompt.into());
    argv
}

/// Minimal env every task container gets (recon-verified): the
/// runner-image PATH (cargo lives in `/usr/local/cargo/bin`), `HOME=/tmp`
/// (writable, no host home mounted), and `PI_CODING_AGENT_DIR=/agent` —
/// omp's state dir relocated wholesale. The auth files (host `config.yml`
/// and `models.yml`) are mounted read-only inside `/agent`, and the host
/// memory root (`~/.omp/agent/memories`) read-write at `/agent/memories`,
/// so in-container omp shares the host's memory backend artifacts;
/// `/agent` itself must stay a writable dir for omp's `agent.db`. Those
/// mounts are the flow's business. Standing user context reaches the
/// container through [`with_user_agents_md`] (prompt injection), not
/// context-file discovery — the argv pins `--no-context-files`.
pub const DEFAULT_ENV: &[(&str, &str)] = &[
    (
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/cargo/bin",
    ),
    ("HOME", "/tmp"),
    ("PI_CODING_AGENT_DIR", "/agent"),
];

/// Host user-level omp context file (`AGENTS.md`), same
/// `/home/factory` default convention as the flow's auth mounts. Env:
/// `FACTORY_OMP_AGENTS`. Host sessions get this file injected natively by
/// omp; container runs pin `--no-context-files` (repo context files stay
/// excluded by design), so [`OmpAdapter::run_role`] prepends the same
/// file to every role prompt instead — identical standing user context.
pub fn user_agents_md_path() -> PathBuf {
    std::env::var_os("FACTORY_OMP_AGENTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/factory/.omp/agent/AGENTS.md"))
}

/// Read the user context file; missing/unreadable is `None` — user
/// context is additive and never fails a run.
fn load_user_agents_md(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// The trilium server's `Authorization` value from a host `mcp.json`
/// text — the credential the flow stages (trilium-only slice) into
/// every task container's `/agent/mcp.json`. Pure text-in/value-out so
/// the parse is unit-testable without touching the host file.
fn trilium_token_from_mcp_json(text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    value
        .get("mcpServers")?
        .get("trilium")?
        .get("headers")?
        .get("Authorization")?
        .as_str()
        .map(str::to_string)
}

/// Resolve the host trilium token daemon-side (env `FACTORY_MCP_JSON`,
/// default `/home/factory/.omp/agent/mcp.json` — the same convention
/// the flow's scratch staging and the gist-token resolver read).
/// Missing/unreadable is `None`: redaction is additive and never fails
/// a run.
fn load_trilium_token() -> Option<String> {
    let path = std::env::var_os("FACTORY_MCP_JSON")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/factory/.omp/agent/mcp.json"));
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| trilium_token_from_mcp_json(&text))
}

/// Prepend the user-context block to a role prompt. `None`/blank context
/// returns the prompt unchanged. The header marks the block host-sourced:
/// its paths (e.g. `/mnt/coldStorage`, Trilium note references) may not
/// exist inside the container, whose task repo lives at `/work`.
pub fn with_user_agents_md(prompt: &str, context: Option<&str>) -> String {
    let Some(ctx) = context.map(str::trim).filter(|c| !c.is_empty()) else {
        return prompt.to_string();
    };
    format!(
        "## User context (host AGENTS.md)\n\n\
         Standing user-level guidance from the host machine. Its paths \
         (e.g. `/mnt/coldStorage`, host-side Trilium note references) refer \
         to the host and may not exist inside this container; the task repo \
         is `/work`.\n\n\
         {ctx}\n\n---\n\n{prompt}"
    )
}

/// The fixed container path of the tool-disclosure overlay: the flow
/// stages `disclosure.yml` (the pinned `tools.xdev` / `tools.xdevDocs`
/// stance) into the per-task `/agent` scratch — a mount every launch
/// already carries, so no new `Mount` and nothing new for
/// `factory-exec::spec_violations` to judge. [`build_spec`] passes this
/// path via `--config` exactly when the launch carries a disclosure
/// block (the atomic pair).
pub const DISCLOSURE_OVERLAY_PATH: &str = "/agent/disclosure.yml";

/// Prepend the tool-disclosure block (the staged-MCP catalog: tool list
/// and on-demand `xd://` protocol, `prompts/tool-disclosure.md`) above a
/// role prompt. `None`/blank returns the prompt unchanged — the same
/// additive-never-fails shape as [`with_user_agents_md`]. The block
/// carries its own title; the `---` separator ends the standing-context
/// region the same way [`with_user_agents_md`] does. Composition:
/// `run_role` applies this INSIDE the user-context wrap, so the final
/// prompt reads `[user AGENTS.md] --- [tool disclosure] --- [role prompt]`.
pub fn with_tool_disclosure(prompt: &str, disclosure: Option<&str>) -> String {
    let Some(block) = disclosure.map(str::trim).filter(|b| !b.is_empty()) else {
        return prompt.to_string();
    };
    format!("{block}\n\n---\n\n{prompt}")
}

/// The env a built agent spec carries: `DEFAULT_ENV` plus the launch's
/// assignments, DEFAULT_ENV first with assignments OVERRIDING by name
/// (never a duplicate name). One function because the status preview
/// (`flow::effective_spec`) and the real launch (`build_spec`) must agree
/// byte-for-byte on the merged view (M4-review nit 23: the preview used to
/// re-implement this merge as an append, a second convention).
pub fn merge_env_assignments(extra: &[(String, String)]) -> Vec<(String, String)> {
    let mut env_assignments: Vec<(String, String)> = DEFAULT_ENV
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    for (name, value) in extra {
        match env_assignments.iter_mut().find(|(n, _)| n == name) {
            Some(slot) => slot.1 = value.clone(),
            None => env_assignments.push((name.clone(), value.clone())),
        }
    }
    env_assignments
}

/// Pure spec assembly (docker never touched): worktree mount rw|ro per
/// role, extra mounts and cache volumes passed through untouched, and the
/// env gated to exactly the assignment names — [`merge_env_assignments`].
/// `factory-exec::spec_violations` still
/// runs at `DockerSandbox::run`, so a forbidden mount or credential-shaped
/// name fails the launch here too. `task_id` is recovered from the
/// `factory-task<id>-…` convention purely for labeling.
pub fn build_spec(launch: &OmpLaunch, prompt: &str, timeout_secs: u64) -> TaskSpec {
    let env_assignments = merge_env_assignments(&launch.env_assignments);
    let env_allowlist = env_assignments.iter().map(|(k, _)| k.clone()).collect();
    // Atomic disclosure pair (gap 7): the `--config` overlay rides ONLY
    // with the disclosure block — one `Option` drives both halves, so a
    // launch can never carry the pinned stance without the block that
    // advertises the surface (or vice versa). The path is the fixed
    // container location the flow stages `disclosure.yml` into; the
    // spec otherwise differs from baseline in `command` alone (no new
    // mounts, env, or egress — `spec_violations` never sees the file).
    let overlay = launch
        .tool_disclosure
        .as_ref()
        .map(|_| DISCLOSURE_OVERLAY_PATH);
    TaskSpec {
        task_id: task_id_from_container_name(&launch.container_name),
        runner_image: launch.runner_image.clone(),
        worktree: launch.worktree.clone(),
        network: launch.network,
        // Allowlist derivation is name-only: every assignment name the
        // orchestrator built is allowlisted by construction, and
        // `spec_violations` still judges the merged result at launch.
        // No credential rides env OR a file mount — task containers
        // carry no GitHub credential at all (2026-12-11 audit; the
        // daemon pushes over the deploy key).
        env_allowlist,
        mounts: launch.mounts.clone(),
        cache_volumes: launch.cache_volumes.clone(),
        container_name: launch.container_name.clone(),
        worktree_readonly: launch.worktree_readonly,
        command: omp_argv(
            prompt,
            timeout_secs,
            launch.models.first().map(String::as_str),
            overlay,
        ),
        env_assignments,
        // Agent launches keep the credential-env rule in full (§10).
        allow_credential_env: false,
        // M4 pass-through: the orchestrator owns the egress list.
        egress: launch.egress.clone(),
    }
}

fn task_id_from_container_name(name: &str) -> u64 {
    name.strip_prefix("factory-task")
        .and_then(|rest| rest.split('-').next())
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0)
}

/// One attempt's classified outcome inside a model failover chain
/// (gap P1.1). The failure-kind split IS the switch rule:
/// **provider-class** failures (`ProviderFailed`: non-zero exit — model
/// not found, provider down, auth; `LaunchFailed`: docker/spec failure)
/// advance the chain; **model-behavior** outcomes (`Finished`: the run
/// completed or was interrupted; `ParseFailed`: exit 0 with a
/// gated/aborted stream — timeout or malformed verdict) end it — those
/// belong to the flow's existing recovery machinery (plan cycles, review
/// rounds, next-tick re-dispatch), and retrying a model-behavior outcome
/// on another model doubles cost without a defined benefit.
enum AttemptOutcome {
    /// Completed/Interrupted: the chain ends here, the result returns.
    Finished(AgentResult),
    /// Non-zero exit: the chain advances; the usage accumulates.
    ProviderFailed(AgentResult),
    /// Docker/spec launch failure: the chain advances; on exhaustion it
    /// surfaces as a `Launch` error naming the models tried.
    LaunchFailed(RuntimeError),
    /// Exit 0 with a gated stream: the chain ends, the `Err` surfaces.
    ParseFailed(RuntimeError),
}

/// Drives the ordered model chain: one attempt per model, in declared
/// order; an empty chain runs exactly ONE host-default attempt (`None`
/// model, no `--model` flag) — byte-identical to a registry without a
/// `[repos.models]` table.
///
/// Usage sums across ALL attempts into the returned `AgentResult.usage`
/// (12A §10 budget accounting sees every token burned, including the
/// failed ones); a `ParseFailed` drops usage, matching `?`-propagation —
/// the on-disk per-attempt traces carry the events.
///
/// Exhaustion is decided by the LAST attempt's failure class: a non-zero
/// exit returns the last `Failed` result (summed usage) as `Ok` — the
/// callers' existing `RunStatus::Failed` handling is unchanged — and a
/// launch error surfaces as `Err(Launch)` naming the models tried (an
/// empty chain keeps the bare error: no chain, nothing "tried").
///
/// Pure: the closure is the only seam — `DockerSandbox` is a unit struct
/// with an inherent `run` and no injection point, so the policy lives
/// here, testable without docker.
fn drive_model_chain<F>(models: &[String], mut run_one: F) -> Result<AgentResult, RuntimeError>
where
    F: FnMut(Option<&str>) -> AttemptOutcome,
{
    let attempts = models.len().max(1);
    let mut burned = RunUsage::default();
    // The LAST attempt's failure class decides exhaustion; each failure
    // clears the other's slot, so "last" is exact.
    let mut last_failed: Option<AgentResult> = None;
    let mut last_launch: Option<RuntimeError> = None;
    for i in 0..attempts {
        match run_one(models.get(i).map(String::as_str)) {
            AttemptOutcome::Finished(mut result) => {
                result.usage = sum_usage(burned, result.usage);
                return Ok(result);
            }
            AttemptOutcome::ProviderFailed(result) => {
                burned = sum_usage(burned, result.usage);
                last_failed = Some(result);
                last_launch = None;
            }
            AttemptOutcome::LaunchFailed(err) => {
                last_failed = None;
                last_launch = Some(err);
            }
            AttemptOutcome::ParseFailed(err) => return Err(err),
        }
    }
    if let Some(err) = last_launch {
        return Err(if models.is_empty() {
            err
        } else {
            RuntimeError::Launch(format!(
                "{err} (model chain exhausted; tried: {})",
                models.join(", ")
            ))
        });
    }
    let mut result = last_failed.expect("the chain ran at least one attempt");
    result.usage = burned;
    Ok(result)
}

fn sum_usage(a: RunUsage, b: RunUsage) -> RunUsage {
    RunUsage {
        tokens: a.tokens + b.tokens,
        tool_calls: a.tool_calls + b.tool_calls,
    }
}

/// The container name of one failover-chain attempt: the launch's base
/// name for the first attempt, `-m<attempt>`-suffixed from the second
/// on (`-m2`, `-m3`, …). Docker `--rm` reaps finished containers, but
/// unique names keep the trace stems distinct (every attempt's redacted
/// trace lands on disk — the audit trail of what was tried) and the
/// cancel handles clean.
fn attempt_container_name(base: &str, attempt: usize) -> String {
    if attempt <= 1 {
        base.to_string()
    } else {
        format!("{base}-m{attempt}")
    }
}

/// Runs roles as omp headless inside runner containers and persists every
/// run's redacted trace next to the flow's other artifacts.
pub struct OmpAdapter {
    pub sandbox: DockerSandbox,
    pub traces_dir: PathBuf,
    /// The standing trace-redaction inventory (11A §6, M4): secret NAME →
    /// VALUE pairs resolved daemon-side — `RepoConfig.secrets` names
    /// against the daemon env, plus the GitHub token content — assembled
    /// at construction by the worker/CLI callers. The redactor is applied
    /// to every trace body before the bytes hit disk.
    pub traces_redactions: Vec<(String, String)>,
}

impl OmpAdapter {
    pub fn new(
        sandbox: DockerSandbox,
        traces_dir: PathBuf,
        traces_redactions: Vec<(String, String)>,
    ) -> Self {
        Self {
            sandbox,
            traces_dir,
            traces_redactions,
        }
    }

    /// Launches omp on `prompt_text` per `launch`, walking the launch's
    /// model failover chain (gap P1.1): one attempt per model, declared
    /// order; provider-class failures advance the chain
    /// ([`drive_model_chain`]), an empty chain is the single
    /// host-default attempt — byte-identical to before the models table
    /// existed. Every attempt's redacted trace is persisted *before*
    /// anything is interpreted (the per-attempt container name is the
    /// trace stem, so the trail of what was tried is on disk), then the
    /// run is gated on its event stream (`parse_run_output`) so
    /// `AgentResult.output` is the final assistant text — the verdict
    /// source for `parse_planner` / `parse_implementer`. A run whose
    /// stream is missing or gated out (`stopReason != stop`, e.g.
    /// timeout-killed "aborted") is a Parse failure even when the
    /// container exited 0; a non-zero exit is `Failed` with the
    /// (in-memory) stdout kept for triage.
    pub fn run_role(
        &self,
        launch: &OmpLaunch,
        prompt_text: &str,
        timeout_secs: u64,
    ) -> Result<AgentResult, RuntimeError> {
        // Progressive tool disclosure (gap 7): the flow-staged catalog
        // block sits between the user context and the role prompt —
        // applied FIRST so the final prompt reads `[user AGENTS.md]
        // --- [tool disclosure] --- [role prompt]`. The same field pins
        // the `--config` overlay in `build_spec` (atomic pair).
        let prompt_text = with_tool_disclosure(prompt_text, launch.tool_disclosure.as_deref());
        // Standing user context (see [`with_user_agents_md`]): the same
        // host AGENTS.md host sessions get injected natively, prepended
        // here because the argv pins `--no-context-files`.
        let user_context = load_user_agents_md(&user_agents_md_path());
        let prompt_text = with_user_agents_md(&prompt_text, user_context.as_deref());
        // The effective redaction inventory for this run: the adapter's
        // standing pairs (registry secret names + daemon env values +
        // the GitHub token), assembled at construction (11A §6). Task
        // containers carry no credential, so there is no per-launch
        // pair to merge. The trilium MCP token rides the container's
        // `/agent/mcp.json` (flow-staged file, never env/argv): a trace
        // echoing it is scrubbed like the other inventory values
        // (11A §6). Computed once — stable across the chain's attempts.
        let mut redactions: Vec<(String, String)> = self.traces_redactions.clone();
        if let Some(token) = load_trilium_token() {
            redactions.push(("trilium_token".into(), token));
        }
        let redaction_refs: Vec<(&str, &str)> = redactions
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        // Per-attempt launch clone: the attempt's model alone
        // (`build_spec` takes `.first()`, so the chain never rides a
        // spec twice), and from attempt 2 on a unique container name
        // (`-m2`, `-m3`, …). Docker `--rm` reaps finished containers,
        // but unique names keep traces (the stem IS the container name)
        // and cancel handles clean, and every attempt's redacted trace
        // lands on disk: the audit trail of what was tried.
        let mut attempt = 0usize;
        drive_model_chain(&launch.models, |model| {
            attempt += 1;
            let mut attempt_launch = launch.clone();
            attempt_launch.models = model.map(|m| vec![m.to_string()]).unwrap_or_default();
            attempt_launch.container_name = attempt_container_name(&launch.container_name, attempt);
            self.run_attempt(&attempt_launch, &prompt_text, timeout_secs, &redaction_refs)
        })
    }

    /// One attempt of the chain: builds the spec carrying the attempt's
    /// model, runs it, persists the redacted trace under the attempt's
    /// container name, and classifies the outcome for
    /// [`drive_model_chain`].
    fn run_attempt(
        &self,
        launch: &OmpLaunch,
        prompt_text: &str,
        timeout_secs: u64,
        redactions: &[(&str, &str)],
    ) -> AttemptOutcome {
        let spec = build_spec(launch, prompt_text, timeout_secs);
        let exec = match DockerSandbox::run(&spec, None) {
            Ok(exec) => exec,
            Err(e) => {
                return AttemptOutcome::LaunchFailed(match e {
                    ExecError::SpecViolations(v) => {
                        RuntimeError::Launch(format!("launch rejected: {v:?}"))
                    }
                    ExecError::Docker(d) => RuntimeError::Launch(d),
                });
            }
        };
        // Accounting comes from the same captured stdout the trace was
        // just built from — the run is never re-executed for it, and a
        // failed run still reports what it burned. A trace that cannot
        // be written fails the attempt: the trace is a mandated artifact,
        // not a best-effort side effect (launch class — an io fault, not
        // model behavior).
        let trace_path = match write_trace(
            &self.traces_dir,
            &launch.container_name,
            &exec.stdout,
            &exec.stderr,
            redactions,
        ) {
            Ok(path) => path,
            Err(e) => return AttemptOutcome::LaunchFailed(e),
        };
        let usage = extract_run_usage(&exec.stdout);
        if exec.exit_code != 0 {
            return AttemptOutcome::ProviderFailed(AgentResult {
                run_id: launch.container_name.clone(),
                status: RunStatus::Failed,
                output: exec.stdout,
                tool_trace_path: trace_path.to_string_lossy().into_owned(),
                artifacts: Vec::new(),
                usage,
            });
        }
        match parse_run_output(&exec.stdout, &exec.stderr) {
            Ok(final_text) => AttemptOutcome::Finished(AgentResult {
                run_id: launch.container_name.clone(),
                status: RunStatus::Completed,
                output: final_text,
                tool_trace_path: trace_path.to_string_lossy().into_owned(),
                artifacts: Vec::new(),
                usage,
            }),
            Err(e) => AttemptOutcome::ParseFailed(e),
        }
    }
}

/// Interprets an omp `--mode json` stdout stream (one JSON event per
/// line): the final assistant text is the LAST line with
/// `{"type":"message_end"}` whose `message.role` is `"assistant"`, taken
/// as its `content[]` items of type `"text"` joined with newlines. Hard
/// gate: that message's `stopReason` must be `"stop"` — anything else
/// (notably `"aborted"` on timeout-killed runs) fails the run, since a
/// truncated turn has no trustworthy verdict. No assistant `message_end`
/// at all is likewise a Parse error (stderr tail quoted for triage).
/// This parse sees the in-memory streams; on-disk traces are redacted at
/// write time (`write_trace`, 11A §6), never after the fact.
pub fn parse_run_output(stdout: &str, stderr: &str) -> Result<String, RuntimeError> {
    let mut last_assistant: Option<Value> = None;
    for line in stdout.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if event["type"] != "message_end" || event["message"]["role"] != "assistant" {
            continue;
        }
        last_assistant = Some(event["message"].clone());
    }
    let message = last_assistant.ok_or_else(|| {
        let tail = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("<no stderr>");
        RuntimeError::Parse(format!(
            "no assistant message_end in omp stream; stderr tail: {tail}"
        ))
    })?;
    let stop_reason = message["stopReason"].as_str().unwrap_or("");
    if stop_reason != "stop" {
        let error_message = message.get("errorMessage").and_then(Value::as_str);
        return Err(RuntimeError::Parse(format!(
            "omp stopReason={stop_reason} errorMessage={error_message:?}"
        )));
    }
    let text = message["content"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|item| item["type"] == "text")
                .filter_map(|item| item["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    Ok(text)
}

/// The `{"type":"session"}` event's `id`, if present — trace header
/// metadata for correlating a trace file with omp's own records.
fn omp_session_id(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["type"] == "session")
        .and_then(|event| event["id"].as_str().map(str::to_owned))
}

/// Writes `traces_dir/<container_name>.trace.txt` (creating the directory)
/// as the event stream plus stderr under a separator, with the omp session
/// id in a header line when the stream carried one; returns the path. The
/// FULL body (header + stdout + stderr) passes through
/// `factory_store::redaction::redact` against `redactions` (11A §6, M4):
/// the invariant is redact→write — raw bytes never reach disk, so a
/// secret that crossed into the container's output cannot survive in the
/// trace corpus. A trace that cannot be written fails the run: the trace
/// is a mandated artifact, not a best-effort side effect.
fn write_trace(
    traces_dir: &Path,
    container_name: &str,
    stdout: &str,
    stderr: &str,
    redactions: &[(&str, &str)],
) -> Result<PathBuf, RuntimeError> {
    std::fs::create_dir_all(traces_dir)
        .map_err(|e| RuntimeError::Launch(format!("traces dir {}: {e}", traces_dir.display())))?;
    let path = traces_dir.join(format!("{container_name}.trace.txt"));
    let header = omp_session_id(stdout)
        .map(|id| format!("# omp session {id}\n"))
        .unwrap_or_default();
    let body = redact(
        &format!("{header}{stdout}\n--- stderr ---\n{stderr}"),
        redactions,
    );
    std::fs::write(&path, body)
        .map_err(|e| RuntimeError::Launch(format!("trace {}: {e}", path.display())))?;
    Ok(path)
}

/// Extracts the machine verdict from a final assistant message: the LAST
/// fenced ```json block wins (earlier fences are examples inside prose),
/// and a bare JSON object ending the message is accepted as a fallback.
/// Fenced blocks parse strictly — a malformed last json fence is a Parse
/// error, not a hint to keep hunting backwards.
pub fn extract_verdict_json(final_text: &str) -> Result<Value, RuntimeError> {
    match last_json_fence(final_text) {
        Some(body) => serde_json::from_str(&body)
            .map_err(|e| RuntimeError::Parse(format!("last json fence unparseable: {e}"))),
        None => trailing_bare_json(final_text)
            .and_then(|s| serde_json::from_str(s).ok())
            .ok_or_else(|| {
                RuntimeError::Parse(
                    "no verdict json: no ```json fence and no trailing bare object".into(),
                )
            }),
    }
}

/// CommonMark-style fence scan: a fence line is ≥3 backticks at its first
/// non-space; only a backtick-only line at least as long closes it, so
/// shorter fences inside a longer block are content and backticks inside
/// string lines never fence. Returns the body of the last block whose info
/// string starts with `json`; an unterminated trailing block counts (the
/// message ends anyway).
fn last_json_fence(text: &str) -> Option<String> {
    struct Open {
        ticks: usize,
        is_json: bool,
        body: String,
    }
    let mut open: Option<Open> = None;
    let mut last_json: Option<String> = None;
    for line in text.lines() {
        let t = line.trim_start();
        let ticks = t.bytes().take_while(|b| *b == b'`').count();
        if ticks < 3 {
            if let Some(o) = &mut open {
                o.body.push_str(line);
                o.body.push('\n');
            }
            continue;
        }
        let info = t[ticks..].trim();
        match &mut open {
            // A closing fence carries no info string and must be at least
            // as long as its opener.
            Some(o) if info.is_empty() && ticks >= o.ticks => {
                if o.is_json {
                    last_json = Some(std::mem::take(&mut o.body));
                }
                open = None;
            }
            Some(o) => {
                o.body.push_str(line);
                o.body.push('\n');
            }
            None => {
                open = Some(Open {
                    ticks,
                    is_json: info.to_ascii_lowercase().starts_with("json"),
                    body: String::new(),
                })
            }
        }
    }
    if let Some(o) = open {
        if o.is_json {
            last_json = Some(o.body);
        }
    }
    last_json
}

/// The JSON object ending the message (only trailing whitespace after it),
/// located by backward brace matching from the last `}` — inner objects
/// don't confuse it. Braces inside string values are the known blind spot
/// of this heuristic fallback; the prompts mandate fenced verdicts.
fn trailing_bare_json(text: &str) -> Option<&str> {
    let end = text.rfind('}')?;
    if !text[end + 1..].trim().is_empty() {
        return None;
    }
    let mut depth: i64 = 0;
    for i in (0..=end).rev() {
        match text.as_bytes()[i] {
            b'}' => depth += 1,
            b'{' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[i..=end]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parsed planner verdict; unknown fields are allowed (the model may add
/// context), `status` is `"plan"` or `"ask"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannerVerdict {
    pub status: String,
    #[serde(default)]
    pub questions: Vec<String>,
    pub tier: Option<String>,
    /// The PR/commit title: one line, imperative, ≤72 chars — "this becomes
    /// the PR title; the plan details stay in `summary`". The orchestrator
    /// binds it into the plan body as its first heading (approval covers the
    /// exact title that ships) and normalizes/truncates it mechanically, so
    /// a chatty planner can never ship a paragraph as a title.
    pub title: Option<String>,
    pub summary: Option<String>,
    pub scope_paths: Option<Vec<String>>,
    pub protected_path_decls: Option<Vec<String>>,
    pub acceptance_criteria: Option<Vec<String>>,
    /// Deterministic commands bound to acceptance criteria (8A §3,
    /// criterion evidence record): each entry pairs a criterion (copied
    /// verbatim — execution-side matching is trimmed exact text) with the
    /// command the orchestrator executes against the pushed head in the
    /// repo's check sandbox. The bindings ride inside the hash-bound plan
    /// body, so plan approval approves exactly what runs. Absent = no
    /// checks: a verdict without the field parses exactly as before.
    /// Malformed entries (missing `criterion`/`command`) fail `parse_planner`
    /// like any verdict shape error.
    #[serde(default)]
    pub criterion_checks: Option<Vec<CriterionCheck>>,
    /// The plan requirement matrix (P2 of the modulation plan): each row
    /// binds a `REQ-*` requirement to the deterministic command that
    /// verifies it. Lenient at the field level (absent = `None` = the
    /// pre-feature shape); malformed ROWS fail `parse_planner` like any
    /// verdict shape error — bad id shape (`REQ-` prefix contract), empty
    /// `requirement`/`check`, multi-line `check`, or duplicate ids. The
    /// orchestrator's complexity gate demands the matrix on complex plans
    /// and renders it into the hash-bound body.
    #[serde(default)]
    pub requirements: Option<Vec<RequirementRow>>,
    /// The plan's shared contracts (P2 of the modulation plan): the
    /// interfaces slices agree on, as prose lines. Lenient (absent =
    /// `None`); rendered into the plan body when present.
    #[serde(default)]
    pub shared_contracts: Option<Vec<String>>,
}

/// Parsed implementer verdict; `status` is `"done"` or `"blocked"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImplementerVerdict {
    pub status: String,
    pub summary: Option<String>,
    pub evidence: Option<String>,
    pub risk: Option<String>,
    pub how_to_revert: Option<String>,
    /// Visual-evidence claims: mermaid diagram source or committed image
    /// paths. Every claim is validated by the orchestrator against the
    /// worktree before it renders anywhere (the claim is never trusted);
    /// invalid claims are dropped, never fail the stage.
    #[serde(default)]
    pub visuals: Option<Vec<VisualEvidence>>,
    /// The verification commands the run executed (P2 of the modulation
    /// plan): the implementer's structured `checks_run`. Lenient like
    /// `visuals` (absent = `None` = the pre-feature shape) — but the
    /// orchestrator's evidence gate NEVER trusts the self-report: it
    /// cross-checks every claim against the commands actually executed in
    /// the run trace (`extract_tool_calls`), and an unbacked claim is a
    /// refusal citing the claim.
    #[serde(default)]
    pub checks_run: Option<Vec<String>>,
}

/// One visual-evidence item from the implementer verdict. Lenient on
/// purpose: `kind` missing or unknown, an empty `source`/`path`, or an
/// image path outside the task's record-doc images directory (or absent
/// from the worktree) all mean the item is DROPPED with a warning —
/// visuals decorate the PR, they never gate it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualEvidence {
    /// `"mermaid"` or `"image"`.
    #[serde(default)]
    pub kind: String,
    /// Mermaid diagram source (kind = `"mermaid"`); renders as a fenced
    /// block — GitHub renders mermaid natively on PR pages.
    #[serde(default)]
    pub source: Option<String>,
    /// Repo-relative path (kind = `"image"`), under
    /// `docs/factory/task-<id>/images/`; the file MUST exist in the
    /// worktree at PR-build time.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
}

pub fn parse_planner(text: &str) -> Result<PlannerVerdict, RuntimeError> {
    let value = extract_verdict_json(text)?;
    let mut verdict: PlannerVerdict = serde_json::from_value(value)
        .map_err(|e| RuntimeError::Parse(format!("planner verdict: {e}")))?;
    match verdict.status.as_str() {
        "plan" | "ask" => {}
        other => {
            return Err(RuntimeError::Parse(format!(
                "planner status {other:?} is not plan|ask"
            )));
        }
    }
    // The requirement matrix rows are shape-validated here (the same
    // discipline as `criterion_checks`: a malformed entry is a verdict
    // shape error, never a silently dropped row). The complexity gate
    // downstream decides WHETHER a complex plan must carry them.
    if let Some(reqs) = &mut verdict.requirements {
        let mut seen: Vec<&str> = Vec::new();
        for r in reqs.iter() {
            if !valid_req_id(&r.id) {
                return Err(RuntimeError::Parse(format!(
                    "requirement id {:?} is not REQ-<suffix> (the matrix id contract)",
                    r.id
                )));
            }
            if r.requirement.trim().is_empty() {
                return Err(RuntimeError::Parse(format!(
                    "requirement {} carries an empty `requirement`",
                    r.id
                )));
            }
            if r.check.trim().is_empty() || r.check.contains('\n') {
                return Err(RuntimeError::Parse(format!(
                    "requirement {} check must be one non-empty line (got {:?})",
                    r.id, r.check
                )));
            }
            if seen.contains(&r.id.as_str()) {
                return Err(RuntimeError::Parse(format!(
                    "duplicate requirement id {:?}",
                    r.id
                )));
            }
            seen.push(&r.id);
        }
    }
    Ok(verdict)
}

pub fn parse_implementer(text: &str) -> Result<ImplementerVerdict, RuntimeError> {
    let value = extract_verdict_json(text)?;
    let verdict: ImplementerVerdict = serde_json::from_value(value)
        .map_err(|e| RuntimeError::Parse(format!("implementer verdict: {e}")))?;
    match verdict.status.as_str() {
        "done" | "blocked" => Ok(verdict),
        other => Err(RuntimeError::Parse(format!(
            "implementer status {other:?} is not done|blocked"
        ))),
    }
}

/// Parsed reviewer verdict (8A §1–2); unknown fields are allowed.
/// `status` is `"approve"`, `"changes"`, or `"escalate"`; every finding
/// vocabulary is validated by `parse_reviewer`, so downstream mapping to
/// `factory_core::finding` enums cannot miss.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewerVerdict {
    pub status: String,
    #[serde(default)]
    pub findings: Vec<FactoryFinding>,
    pub summary: Option<String>,
    /// Echo of the frozen head SHA the reviewer inspected; MUST equal the
    /// round's SHA when present (8A §1.4).
    pub head_sha: Option<String>,
    /// Tier-raise request (8A §6): `"tier2"|"tier3"`, parsed leniently —
    /// anything else is no raise, never a rejected verdict.
    pub tier_raise: Option<String>,
}

/// One finding as the reviewer phrases it; `severity`/`class` carry the
/// snake_case enum names (8A §2). `line == 0` means whole-file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FactoryFinding {
    pub file: String,
    pub line: u32,
    pub severity: String,
    pub class: String,
    pub rationale: String,
    pub suggested_fix: Option<String>,
}

/// Snake-case `Severity` wire name → core enum; `None` on unknown value.
fn parse_severity(s: &str) -> Option<Severity> {
    match s {
        "info" => Some(Severity::Info),
        "minor" => Some(Severity::Minor),
        "major" => Some(Severity::Major),
        "blocking" => Some(Severity::Blocking),
        "security" => Some(Severity::Security),
        _ => None,
    }
}

/// Snake-case `FindingClass` wire name → core enum; `None` on unknown
/// value.
fn parse_finding_class(s: &str) -> Option<FindingClass> {
    match s {
        "blocking_defect" => Some(FindingClass::BlockingDefect),
        "non_blocking_suggestion" => Some(FindingClass::NonBlockingSuggestion),
        "human_question" => Some(FindingClass::HumanQuestion),
        "false_positive" => Some(FindingClass::FalsePositive),
        "maintainability" => Some(FindingClass::Maintainability),
        _ => None,
    }
}

pub fn parse_reviewer(
    text: &str,
    reviewer: &str,
    head_sha: &str,
) -> Result<ReviewerVerdict, RuntimeError> {
    let value = extract_verdict_json(text)?;
    let mut verdict: ReviewerVerdict = serde_json::from_value(value)
        .map_err(|e| RuntimeError::Parse(format!("{reviewer} verdict: {e}")))?;
    match verdict.status.as_str() {
        "approve" | "changes" | "escalate" => {}
        other => {
            return Err(RuntimeError::Parse(format!(
                "{reviewer} status {other:?} is not approve|changes|escalate"
            )));
        }
    }
    for f in &verdict.findings {
        if parse_severity(&f.severity).is_none() {
            return Err(RuntimeError::Parse(format!(
                "{reviewer} finding severity {:?} is not info|minor|major|blocking|security",
                f.severity
            )));
        }
        if parse_finding_class(&f.class).is_none() {
            return Err(RuntimeError::Parse(format!(
                "{reviewer} finding class {:?} is not blocking_defect|non_blocking_suggestion|human_question|false_positive|maintainability",
                f.class
            )));
        }
    }
    if let Some(cited) = &verdict.head_sha {
        if cited != head_sha {
            return Err(RuntimeError::Parse(format!(
                "{reviewer} verdict cites {cited} but the round is frozen at {head_sha} (8A §1.4)"
            )));
        }
    }
    // Lenient tier-raise parse: only known raise values survive.
    verdict.tier_raise = verdict.tier_raise.filter(|t| t == "tier2" || t == "tier3");
    Ok(verdict)
}

/// Bind parsed findings to reviewer + frozen SHA (8A §1.4: every finding
/// names the reviewer and the SHA it was inspected against). The
/// vocabularies were validated by `parse_reviewer`, so the enum mapping
/// cannot miss.
pub fn reviewer_findings(v: &ReviewerVerdict, reviewer: &str, head_sha: &str) -> Vec<Finding> {
    v.findings
        .iter()
        .map(|f| Finding {
            reviewer: reviewer.to_string(),
            head_sha: head_sha.to_string(),
            file: f.file.clone(),
            line: f.line,
            severity: parse_severity(&f.severity).expect("severity validated by parse_reviewer"),
            class: parse_finding_class(&f.class).expect("class validated by parse_reviewer"),
            rationale: f.rationale.clone(),
            suggested_fix: f.suggested_fix.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(container_name: &str, readonly: bool) -> OmpLaunch {
        OmpLaunch {
            runner_image: "factory-runner-rust:local".into(),
            worktree: "/worktrees/discordmod/7".into(),
            worktree_readonly: readonly,
            mounts: vec![Mount {
                host: "/run/secrets/discordmod_omp_config.yml".into(),
                container: "/agent/config.yml".into(),
                read_only: true,
                repo_store: false,
                skills: false,
            }],
            env_assignments: vec![("GIT_TERMINAL_PROMPT".into(), "0".into())],
            cache_volumes: vec![CacheVolume {
                name: "cargo-registry-discordmod".into(),
                container: "/usr/local/cargo/registry".into(),
            }],
            network: NetworkPolicy::GithubOnly,
            egress: vec![],
            tool_disclosure: None,
            container_name: container_name.into(),
            models: vec![],
        }
    }

    #[test]
    fn implementer_shape_spec_carries_dac_override() {
        // Task 74 / 2026-12-22: build_spec wires worktree_readonly through
        // to the spec, and docker_args turns the writable-worktree
        // (implementer) shape into the --cap-add DAC_OVERRIDE launch that
        // fixes the git-provisioning wall. End-to-end pin: launch -> spec
        // -> argv.
        let launch = launch("factory-task1-implementer-1", false);
        let spec = build_spec(&launch, "prompt", 60);
        let args = factory_exec::docker_args(&spec);
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--cap-add" && w[1] == "DAC_OVERRIDE"),
            "implementer shape must carry --cap-add DAC_OVERRIDE: {args:?}"
        );
    }

    #[test]
    fn planner_shape_spec_drops_dac_override() {
        // The planner (worktree_readonly) never writes the worktree, so its
        // spec keeps the full capability drop.
        let launch = launch("factory-task1-planner-1", true);
        let spec = build_spec(&launch, "prompt", 60);
        let args = factory_exec::docker_args(&spec);
        assert!(
            !args.windows(2).any(|w| w[0] == "--cap-add"),
            "planner shape must not carry --cap-add: {args:?}"
        );
    }

    #[test]
    fn extract_last_json_fence_wins() {
        let text = "Example first:\n```json\n{\"status\":\"ask\",\"questions\":[\"stale\"]}\n```\n\
                    Procedure:\n```sh\ncargo test\n```\nFinal verdict:\n\
                    ```json\n{\"status\":\"done\",\"summary\":\"second\"}\n```\nDone.";
        let v = extract_verdict_json(text).unwrap();
        assert_eq!(v["status"], "done");
        assert_eq!(v["summary"], "second");
    }

    #[test]
    fn extract_ignores_inner_backticks_and_shorter_fences() {
        // Backticks mid-line (inside a JSON string) must not fence; an
        // earlier json block must lose to the final one.
        let text = "```json\n{\"status\":\"ask\"}\n```\nprose\n```json\n\
                    {\"status\":\"plan\",\"summary\":\"a line with ``` backticks inline\"}\n```";
        let v = extract_verdict_json(text).unwrap();
        assert_eq!(v["status"], "plan");
        assert_eq!(v["summary"], "a line with ``` backticks inline");
    }

    #[test]
    fn extract_nested_internal_fences_are_content() {
        // A 3-tick json example pair nested inside a 4-tick wrapper must not
        // pair with the outer close; the real trailing verdict wins. A naive
        // "last ``` splits the block" scanner breaks on this.
        let text = "Example format:\n````\n```json\n{\"status\":\"ask\"}\n```\n````\n\n\
                    My verdict:\n```json\n{\"status\":\"done\",\"summary\":\"y\"}\n```";
        let v = extract_verdict_json(text).unwrap();
        assert_eq!(v["status"], "done");
    }

    #[test]
    fn extract_unterminated_trailing_fence_counts() {
        let text = "verdict:\n```json\n{\"status\":\"blocked\",\"summary\":\"ran out\"}\n";
        let v = extract_verdict_json(text).unwrap();
        assert_eq!(v["status"], "blocked");
    }

    #[test]
    fn extract_falls_back_to_trailing_bare_object() {
        let text = "I finished the work, nested braces included: {\"status\":\"done\",\"summary\":{\"inner\":{\"deep\":1}}}\n\n";
        let v = extract_verdict_json(text).unwrap();
        assert_eq!(v["status"], "done");
        assert_eq!(v["summary"]["inner"]["deep"], 1);
    }

    #[test]
    fn extract_none_or_malformed_is_parse_error() {
        assert!(matches!(
            extract_verdict_json("just prose, no json"),
            Err(RuntimeError::Parse(_))
        ));
        // object mid-message, not trailing ⇒ no fallback
        assert!(matches!(
            extract_verdict_json("{\"a\":1} then more prose"),
            Err(RuntimeError::Parse(_))
        ));
        // malformed last fence is strict-fatal, not a cue to hunt backwards
        assert!(matches!(
            extract_verdict_json("```json\n{\"status\":\"done\",}\n```"),
            Err(RuntimeError::Parse(_))
        ));
    }

    #[test]
    fn parse_planner_plan_variant() {
        let text = "Here is my plan.\n```json\n{\"status\":\"plan\",\"tier\":\"tier2\",\
            \"title\":\"Add a dark-mode toggle\",\"summary\":\"## Plan\\nstep 1\",\
            \"scope_paths\":[\"src/**\"],\
            \"protected_path_decls\":[\"Makefile\"],\"acceptance_criteria\":[\"cargo test green\"],\
            \"extra_model_field\":\"ignored\"}\n```";
        let v = parse_planner(text).unwrap();
        assert_eq!(
            v,
            PlannerVerdict {
                status: "plan".into(),
                questions: vec![],
                tier: Some("tier2".into()),
                title: Some("Add a dark-mode toggle".into()),
                summary: Some("## Plan\nstep 1".into()),
                scope_paths: Some(vec!["src/**".into()]),
                protected_path_decls: Some(vec!["Makefile".into()]),
                acceptance_criteria: Some(vec!["cargo test green".into()]),
                criterion_checks: None,
                requirements: None,
                shared_contracts: None,
            }
        );
        // A verdict WITHOUT title still parses (None) — the orchestrator
        // derives a fallback title mechanically; the contract never fails
        // a stage over a missing cosmetic field.
        let no_title = parse_planner(
            "```json\n{\"status\":\"plan\",\"tier\":\"tier1\",\
            \"summary\":\"s\",\"scope_paths\":[\"src/**\"],\"acceptance_criteria\":[\"green\"]}\n```",
        )
        .unwrap();
        assert_eq!(no_title.title, None);
    }

    #[test]
    fn parse_planner_ask_variant() {
        let text = "```json\n{\"status\":\"ask\",\"questions\":[\"Q1?\",\"Q2?\"]}\n```";
        let v = parse_planner(text).unwrap();
        assert_eq!(v.status, "ask");
        assert_eq!(v.questions, vec!["Q1?", "Q2?"]);
        assert_eq!(v.summary, None);
    }

    #[test]
    fn parse_planner_malformed_status() {
        assert!(matches!(
            parse_planner("```json\n{\"status\":\"shipit\"}\n```"),
            Err(RuntimeError::Parse(_))
        ));
        assert!(matches!(
            parse_planner("```json\n{\"tier\":\"tier1\"}\n```"),
            Err(RuntimeError::Parse(_))
        ));
    }

    #[test]
    fn parse_planner_carries_criterion_checks() {
        let text = "```json\n{\"status\":\"plan\",\"tier\":\"tier1\",\"summary\":\"s\",\
            \"scope_paths\":[\"src/**\"],\"acceptance_criteria\":[\"cargo test green\"],\
            \"criterion_checks\":[{\"criterion\":\"cargo test green\",\"command\":\"cargo test --workspace\"}]}\n```";
        let v = parse_planner(text).unwrap();
        assert_eq!(
            v.criterion_checks,
            Some(vec![factory_core::criterion::CriterionCheck {
                criterion: "cargo test green".into(),
                command: "cargo test --workspace".into(),
            }])
        );
    }

    #[test]
    fn parse_planner_without_criterion_checks_is_none() {
        // Backward compat: a verdict without the field parses exactly as
        // before the field existed — the orchestrator executes zero checks.
        let v = parse_planner(
            "```json\n{\"status\":\"plan\",\"tier\":\"tier1\",\"summary\":\"s\",\
             \"scope_paths\":[\"src/**\"],\"acceptance_criteria\":[\"green\"]}\n```",
        )
        .unwrap();
        assert_eq!(v.criterion_checks, None);
    }

    #[test]
    fn parse_planner_criterion_checks_malformed_fails() {
        // An entry missing `command` is a verdict shape error like any
        // other: the verdict contract is machine-checked, and the
        // execution side never guesses a missing command.
        assert!(matches!(
            parse_planner(
                "```json\n{\"status\":\"plan\",\"criterion_checks\":[{\"criterion\":\"x\"}]}\n```"
            ),
            Err(RuntimeError::Parse(_))
        ));
    }

    #[test]
    fn parse_implementer_done_and_blocked() {
        let done = "Work complete.\n```json\n{\"status\":\"done\",\"summary\":\"built it\",\
            \"evidence\":\"cargo test: 42 passed, exit 0; would not catch flaky timing\",\
            \"risk\":\"worst case: startup crash\",\"how_to_revert\":\"git revert the commit\"}\n```";
        let v = parse_implementer(done).unwrap();
        assert_eq!(v.status, "done");
        assert_eq!(v.how_to_revert.as_deref(), Some("git revert the commit"));
        let blocked = "```json\n{\"status\":\"blocked\",\"summary\":\"plan impossible\"}\n```";
        assert_eq!(parse_implementer(blocked).unwrap().status, "blocked");
        assert!(matches!(
            parse_implementer("```json\n{\"status\":\"wip\"}\n```"),
            Err(RuntimeError::Parse(_))
        ));
    }

    #[test]
    fn parse_implementer_visuals_lenient() {
        // A well-formed visuals array parses; a verdict WITHOUT visuals
        // still parses (None) — visuals decorate the PR, they never gate
        // the stage.
        let with = "```json\n{\"status\":\"done\",\"summary\":\"built it\",\
            \"evidence\":\"green\",\"risk\":\"none\",\"how_to_revert\":\"revert\",\
            \"visuals\":[\
            {\"kind\":\"mermaid\",\"source\":\"graph TD; A-->B\",\"caption\":\"flow\"},\
            {\"kind\":\"image\",\"path\":\"docs/factory/task-1/images/shot.png\",\"caption\":\"UI\"}]}\n```";
        let v = parse_implementer(with).unwrap();
        let visuals = v.visuals.expect("visuals");
        assert_eq!(visuals.len(), 2);
        assert_eq!(visuals[0].kind, "mermaid");
        assert_eq!(visuals[0].source.as_deref(), Some("graph TD; A-->B"));
        assert_eq!(visuals[1].kind, "image");
        assert_eq!(
            visuals[1].path.as_deref(),
            Some("docs/factory/task-1/images/shot.png")
        );
        // Missing visuals key entirely => None, not a parse error.
        let bare = parse_implementer(
            "```json\n{\"status\":\"done\",\"summary\":\"x\",\"evidence\":\"y\",\
            \"risk\":\"z\",\"how_to_revert\":\"w\"}\n```",
        )
        .unwrap();
        assert_eq!(bare.visuals, None);
    }

    #[test]
    fn parse_implementer_checks_run_lenient() {
        // P2: `checks_run` is the structured verification claim. Present
        // => parsed; absent => None (the pre-feature shape still parses —
        // the evidence gate reads the TRACE, never this field, so a
        // missing field is never a parse failure).
        let with = "```json\n{\"status\":\"done\",\"summary\":\"built it\",\
            \"evidence\":\"green\",\"risk\":\"none\",\"how_to_revert\":\"revert\",\
            \"checks_run\":[\"make test\",\"cargo clippy --workspace\"]}\n```";
        let v = parse_implementer(with).unwrap();
        assert_eq!(
            v.checks_run,
            Some(vec![
                "make test".to_string(),
                "cargo clippy --workspace".into()
            ])
        );
        let bare = parse_implementer(
            "```json\n{\"status\":\"done\",\"summary\":\"x\",\"evidence\":\"y\",\
            \"risk\":\"z\",\"how_to_revert\":\"w\"}\n```",
        )
        .unwrap();
        assert_eq!(bare.checks_run, None);
    }

    #[test]
    fn parse_planner_requirements_matrix() {
        // The matrix rows parse and validate: good rows survive, a bad id
        // shape / empty field / duplicate id / multi-line check is a
        // verdict shape error (the same discipline as criterion_checks).
        let good = "```json\n{\"status\":\"plan\",\"tier\":\"tier2\",\"summary\":\"s\",\
            \"scope_paths\":[\"src/**\"],\"acceptance_criteria\":[\"green\"],\
            \"requirements\":[{\"id\":\"REQ-1\",\"requirement\":\"gate refuses\",\
            \"check\":\"cargo test -p factory-orchestrator\"}],\
            \"shared_contracts\":[\"GateRefusal carries the locus\"]}\n```";
        let v = parse_planner(good).unwrap();
        let reqs = v.requirements.expect("requirements");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].id, "REQ-1");
        assert_eq!(reqs[0].check, "cargo test -p factory-orchestrator");
        assert_eq!(
            v.shared_contracts,
            Some(vec!["GateRefusal carries the locus".to_string()])
        );
        // Absent fields => None (byte-identical pre-feature shape).
        let bare = parse_planner(
            "```json\n{\"status\":\"plan\",\"tier\":\"tier1\",\"summary\":\"s\",\
             \"scope_paths\":[\"src/**\"],\"acceptance_criteria\":[\"green\"]}\n```",
        )
        .unwrap();
        assert_eq!(bare.requirements, None);
        assert_eq!(bare.shared_contracts, None);
        // Malformed rows fail the parse.
        for bad in [
            "{\"id\":\"R-1\",\"requirement\":\"x\",\"check\":\"c\"}", // id shape
            "{\"id\":\"REQ-1\",\"requirement\":\"\",\"check\":\"c\"}", // empty requirement
            "{\"id\":\"REQ-1\",\"requirement\":\"x\",\"check\":\"\"}", // empty check
            "{\"id\":\"REQ-1\",\"requirement\":\"x\",\"check\":\"a\\nb\"}", // multi-line
        ] {
            let text = format!(
                "```json\n{{\"status\":\"plan\",\"tier\":\"tier1\",\"summary\":\"s\",\
                 \"scope_paths\":[\"src/**\"],\"acceptance_criteria\":[\"g\"],\
                 \"requirements\":[{bad}]}}\n```"
            );
            assert!(
                matches!(parse_planner(&text), Err(RuntimeError::Parse(_))),
                "bad row must fail: {bad}"
            );
        }
        // Duplicate ids fail.
        let dup = "```json\n{\"status\":\"plan\",\"tier\":\"tier1\",\"summary\":\"s\",\
            \"scope_paths\":[\"src/**\"],\"acceptance_criteria\":[\"g\"],\
            \"requirements\":[{\"id\":\"REQ-1\",\"requirement\":\"a\",\"check\":\"c\"},\
            {\"id\":\"REQ-1\",\"requirement\":\"b\",\"check\":\"d\"}]}\n```";
        assert!(matches!(parse_planner(dup), Err(RuntimeError::Parse(_))));
    }

    #[test]
    fn extract_tool_calls_reads_the_trace_stream() {
        // The G8-pinned stream shape: header line, JSONL events, the
        // stderr separator. Only `tool_execution_start` counts; shell
        // tools carry `args.command`, file tools `args.path`.
        let trace = concat!(
            "# omp session abc123\n",
            "{\"type\":\"session\",\"id\":\"abc123\"}\n",
            "{\"type\":\"tool_execution_start\",\"toolCallId\":\"t1\",\"toolName\":\"bash\",\
             \"args\":{\"command\":\"make test\"},\"intent\":\"run tests\"}\n",
            "{\"type\":\"tool_execution_end\",\"toolCallId\":\"t1\",\"toolName\":\"bash\",\
             \"result\":{},\"isError\":false}\n",
            "{\"type\":\"tool_execution_start\",\"toolCallId\":\"t2\",\"toolName\":\"read\",\
             \"args\":{\"path\":\"src/main.rs\"}}\n",
            "not json at all\n",
            "--- stderr ---\n",
            "{\"type\":\"tool_execution_start\",\"toolCallId\":\"x\",\"toolName\":\"bash\",\
             \"args\":{\"command\":\"rm -rf /\"}}\n",
        );
        let calls = extract_tool_calls(trace);
        assert_eq!(calls.len(), 2, "only the stream's start events count");
        assert_eq!(calls[0].name, "bash");
        assert_eq!(calls[0].command.as_deref(), Some("make test"));
        assert_eq!(calls[0].path, None);
        assert_eq!(calls[1].name, "read");
        assert_eq!(calls[1].path.as_deref(), Some("src/main.rs"));
        assert_eq!(calls[1].command, None);
        // An empty/absent stream yields nothing (the gate refuses on an
        // empty trace — an unreadable one reads as "nothing executed").
        assert!(extract_tool_calls("").is_empty());
        assert!(extract_tool_calls("# omp session x\n").is_empty());
    }

    const FROZEN_SHA: &str = "aa11bb22cc";

    #[test]
    fn parse_reviewer_approve_no_findings() {
        let text = "Reviewed the frozen head.\n```json\n{\"status\":\"approve\",\
            \"summary\":\"clean diff; applied docs/review-guide/rust.md\",\
            \"head_sha\":\"aa11bb22cc\",\"findings\":[],\"tier_raise\":null}\n```";
        let v = parse_reviewer(text, "correctness", FROZEN_SHA).unwrap();
        assert_eq!(v.status, "approve");
        assert!(v.findings.is_empty());
        assert_eq!(v.head_sha.as_deref(), Some(FROZEN_SHA));
        assert_eq!(v.tier_raise, None);
        // findings defaults to empty when the key is absent
        let bare = parse_reviewer(
            "```json\n{\"status\":\"escalate\",\"head_sha\":\"aa11bb22cc\"}\n```",
            "security",
            FROZEN_SHA,
        )
        .unwrap();
        assert!(bare.findings.is_empty());
    }

    #[test]
    fn parse_reviewer_findings_shape() {
        let text = "```json\n{\"status\":\"changes\",\"summary\":\"two items\",\
            \"head_sha\":\"aa11bb22cc\",\"tier_raise\":\"tier3\",\
            \"findings\":[\
            {\"file\":\"src/main.rs\",\"line\":42,\"severity\":\"blocking\",\
            \"class\":\"blocking_defect\",\"rationale\":\"panic on empty input\",\
            \"suggested_fix\":\"guard the slice index\"},\
            {\"file\":\"README.md\",\"line\":0,\"severity\":\"info\",\
            \"class\":\"non_blocking_suggestion\",\"rationale\":\"stale flag table\"}],\
            \"extra_model_field\":\"ignored\"}\n```";
        let v = parse_reviewer(text, "correctness", FROZEN_SHA).unwrap();
        assert_eq!(
            v,
            ReviewerVerdict {
                status: "changes".into(),
                summary: Some("two items".into()),
                head_sha: Some(FROZEN_SHA.into()),
                tier_raise: Some("tier3".into()),
                findings: vec![
                    FactoryFinding {
                        file: "src/main.rs".into(),
                        line: 42,
                        severity: "blocking".into(),
                        class: "blocking_defect".into(),
                        rationale: "panic on empty input".into(),
                        suggested_fix: Some("guard the slice index".into()),
                    },
                    FactoryFinding {
                        file: "README.md".into(),
                        line: 0,
                        severity: "info".into(),
                        class: "non_blocking_suggestion".into(),
                        rationale: "stale flag table".into(),
                        suggested_fix: None,
                    },
                ],
            }
        );
        // lenient tier_raise: unknown values are no raise, not an error
        let lenient = parse_reviewer(
            "```json\n{\"status\":\"approve\",\"tier_raise\":\"tier9\"}\n```",
            "correctness",
            FROZEN_SHA,
        )
        .unwrap();
        assert_eq!(lenient.tier_raise, None);
    }

    #[test]
    fn parse_reviewer_bad_severity_or_class_rejected() {
        let bad_sev = "```json\n{\"status\":\"changes\",\"findings\":[\
            {\"file\":\"a.rs\",\"line\":1,\"severity\":\"critical\",\
            \"class\":\"blocking_defect\",\"rationale\":\"r\"}]}\n```";
        assert!(matches!(
            parse_reviewer(bad_sev, "correctness", FROZEN_SHA),
            Err(RuntimeError::Parse(_))
        ));
        let bad_class = "```json\n{\"status\":\"changes\",\"findings\":[\
            {\"file\":\"a.rs\",\"line\":1,\"severity\":\"major\",\
            \"class\":\"nit\",\"rationale\":\"r\"}]}\n```";
        assert!(matches!(
            parse_reviewer(bad_class, "correctness", FROZEN_SHA),
            Err(RuntimeError::Parse(_))
        ));
        let bad_status = "```json\n{\"status\":\"shipit\"}\n```";
        assert!(matches!(
            parse_reviewer(bad_status, "correctness", FROZEN_SHA),
            Err(RuntimeError::Parse(_))
        ));
    }

    #[test]
    fn parse_reviewer_maintainability_class_accepted() {
        // M5 P1: the maintainability reviewer files against the shared
        // finding vocabulary; its class parses and never blocks by class.
        let text = "```json\n{\"status\":\"changes\",\"findings\":[\
            {\"file\":\"src/lib.rs\",\"line\":12,\"severity\":\"major\",\
            \"class\":\"maintainability\",\"rationale\":\"duplicated gate logic\"}]}\n```";
        let v = parse_reviewer(text, "maintainability", FROZEN_SHA).unwrap();
        let rows = reviewer_findings(&v, "maintainability", FROZEN_SHA);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].class,
            factory_core::finding::FindingClass::Maintainability
        );
        assert_eq!(rows[0].reviewer, "maintainability");
        assert!(!rows[0].blocks(), "class alone never blocks (8A §2)");
    }

    #[test]
    fn parse_reviewer_user_testing_honest_block_accepted() {
        // P1.3: the user-testing validator's honest-block path files a
        // `human_question` finding (app cannot be built/started in-container)
        // against the SAME shared vocabulary; it parses, binds to the
        // reviewer name, and never blocks by class alone.
        let text = "```json\n{\"status\":\"changes\",\"findings\":[\
            {\"file\":\"app\",\"line\":0,\"severity\":\"minor\",\
            \"class\":\"human_question\",\"rationale\":\"backend refuses to \
            start without DISCORD_BOT_TOKEN; no credential may enter the \
            container\"}]}\n```";
        let v = parse_reviewer(text, "user-testing", FROZEN_SHA).unwrap();
        let rows = reviewer_findings(&v, "user-testing", FROZEN_SHA);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].class,
            factory_core::finding::FindingClass::HumanQuestion
        );
        assert_eq!(rows[0].reviewer, "user-testing");
        assert_eq!(rows[0].line, 0, "whole-app scope");
        assert!(!rows[0].blocks(), "class alone never blocks (8A §2)");
    }

    #[test]
    fn parse_reviewer_sha_mismatch_rejected() {
        // absent echo is allowed (lenient); a present one MUST match the
        // frozen round SHA (8A §1.4)
        let absent = "```json\n{\"status\":\"approve\"}\n```";
        assert!(parse_reviewer(absent, "correctness", FROZEN_SHA).is_ok());
        let mismatch = "```json\n{\"status\":\"approve\",\"head_sha\":\"deadbeef\"}\n```";
        assert!(matches!(
            parse_reviewer(mismatch, "correctness", FROZEN_SHA),
            Err(RuntimeError::Parse(_))
        ));
    }

    #[test]
    fn parse_reviewer_no_fence_is_parse_error() {
        assert!(matches!(
            parse_reviewer("looks good to me, approve!", "correctness", FROZEN_SHA),
            Err(RuntimeError::Parse(_))
        ));
    }

    #[test]
    fn reviewer_findings_bind_reviewer_and_sha() {
        let v = parse_reviewer(
            "```json\n{\"status\":\"changes\",\"head_sha\":\"aa11bb22cc\",\"findings\":[\
            {\"file\":\"src/auth.rs\",\"line\":7,\"severity\":\"security\",\
            \"class\":\"blocking_defect\",\"rationale\":\"token logged\",\
            \"suggested_fix\":\"redact\"},\
            {\"file\":\"docs/x.md\",\"line\":0,\"severity\":\"minor\",\
            \"class\":\"human_question\",\"rationale\":\"intended?\"}]}\n```",
            "security",
            FROZEN_SHA,
        )
        .unwrap();
        let rows = reviewer_findings(&v, "security", FROZEN_SHA);
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .all(|f| f.reviewer == "security" && f.head_sha == FROZEN_SHA));
        assert_eq!(rows[0].severity, factory_core::finding::Severity::Security);
        assert_eq!(
            rows[0].class,
            factory_core::finding::FindingClass::BlockingDefect
        );
        assert!(rows[0].blocks());
        assert_eq!(
            rows[1].class,
            factory_core::finding::FindingClass::HumanQuestion
        );
        assert_eq!(rows[1].line, 0);
        assert_eq!(rows[1].suggested_fix, None);
        assert!(!rows[1].blocks());
    }

    #[test]
    fn agent_role_wire_names_and_prompt_files() {
        assert_eq!(AgentRole::from_name("planner"), Some(AgentRole::Planner));
        assert_eq!(
            AgentRole::from_name("implementer"),
            Some(AgentRole::Implementer)
        );
        assert_eq!(
            AgentRole::from_name("correctness"),
            Some(AgentRole::CorrectnessReviewer)
        );
        assert_eq!(
            AgentRole::from_name("security"),
            Some(AgentRole::SecurityReviewer)
        );
        assert_eq!(
            AgentRole::from_name("maintainability"),
            Some(AgentRole::MaintainabilityReviewer)
        );
        assert_eq!(
            AgentRole::from_name("user-testing"),
            Some(AgentRole::UserTester)
        );
        assert_eq!(AgentRole::from_name("qa"), None);
        assert_eq!(AgentRole::Planner.prompt_file(), "planner.md");
        assert_eq!(AgentRole::Implementer.prompt_file(), "implementer.md");
        assert_eq!(
            AgentRole::CorrectnessReviewer.prompt_file(),
            "correctness.md"
        );
        assert_eq!(AgentRole::SecurityReviewer.prompt_file(), "security.md");
        assert_eq!(
            AgentRole::MaintainabilityReviewer.prompt_file(),
            "maintainability.md"
        );
        assert_eq!(AgentRole::UserTester.prompt_file(), "user-testing.md");
    }

    #[test]
    fn build_spec_golden() {
        let l = launch("factory-task7-implementer-1", false);
        let s = build_spec(&l, "do the thing", 900);
        assert_eq!(s.task_id, 7);
        assert_eq!(s.runner_image, "factory-runner-rust:local");
        assert_eq!(s.container_name, "factory-task7-implementer-1");
        assert_eq!(s.worktree, PathBuf::from("/worktrees/discordmod/7"));
        assert!(!s.worktree_readonly);
        assert_eq!(s.network, NetworkPolicy::GithubOnly);
        // Baseline launch (no model, no disclosure): argv carries no
        // `--model` and no `--config`.
        assert_eq!(s.command, omp_argv("do the thing", 900, None, None));
        assert!(!s.command.iter().any(|a| a == "--config"));
        assert_eq!(s.mounts, l.mounts);
        assert_eq!(s.cache_volumes, l.cache_volumes);
        // env is exactly the recon default triple plus the launch
        // assignment; allowlist = assignment names, nothing leaks
        // through unnamed.
        assert_eq!(
            s.env_assignments,
            vec![
                ("PATH".into(), "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/cargo/bin".into()),
                ("HOME".into(), "/tmp".into()),
                ("PI_CODING_AGENT_DIR".into(), "/agent".into()),
                ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ]
        );
        let names: Vec<&str> = s.env_allowlist.iter().map(String::as_str).collect();
        assert_eq!(
            names,
            vec!["PATH", "HOME", "PI_CODING_AGENT_DIR", "GIT_TERMINAL_PROMPT"]
        );
    }

    #[test]
    fn build_spec_planner_is_readonly_and_launch_can_override_default() {
        let mut l = launch("factory-task7-planner-1", true);
        l.env_assignments
            .push(("HOME".into(), "/tmp/custom-home".into()));
        let s = build_spec(&l, "plan", 60);
        assert!(s.worktree_readonly);
        assert_eq!(s.task_id, 7);
        let home = s.env_assignments.iter().find(|(n, _)| n == "HOME").unwrap();
        assert_eq!(home.1, "/tmp/custom-home");
        // exactly one HOME entry despite the override
        assert_eq!(
            s.env_assignments
                .iter()
                .filter(|(n, _)| n == "HOME")
                .count(),
            1
        );
        assert_eq!(s.env_allowlist.iter().filter(|n| *n == "HOME").count(), 1);
    }

    #[test]
    fn build_spec_unknown_container_name_defaults_task_id_zero() {
        let mut l = launch("adhoc-run", false);
        l.container_name = "not-a-factory-name".into();
        assert_eq!(build_spec(&l, "p", 1).task_id, 0);
    }

    #[test]
    fn build_spec_passes_egress_through() {
        // M4 (11A §2): egress is a launch input owned by the flow;
        // `build_spec` mirrors it verbatim. No credential rides the
        // spec at all (2026-12-11 audit): allowlist derivation sees
        // only the orchestrator's env names.
        let mut l = launch("factory-task9-implementer-1", false);
        l.egress = vec![
            factory_exec::EgressDest {
                destination: "192.168.0.126:8088".into(),
                source: factory_exec::EgressSource::RuntimeLlm,
            },
            factory_exec::EgressDest {
                destination: "crates.io".into(),
                source: factory_exec::EgressSource::Registry,
            },
        ];
        let s = build_spec(&l, "go", 600);
        assert_eq!(s.egress, l.egress);
        let names: Vec<&str> = s.env_allowlist.iter().map(String::as_str).collect();
        assert_eq!(
            names,
            vec!["PATH", "HOME", "PI_CODING_AGENT_DIR", "GIT_TERMINAL_PROMPT"]
        );
        assert!(
            factory_exec::spec_violations(&s).is_empty(),
            "{:?}",
            factory_exec::spec_violations(&s)
        );
    }

    #[test]
    fn build_spec_disclosure_overlay_is_atomic_and_spec_clean() {
        // Gap 7 safety: the pinned launch differs from baseline in
        // `command` ALONE — the `--config` overlay appears iff the
        // launch carries the disclosure block, and no mount, env
        // assignment, cache volume, or egress destination changes.
        // `spec_violations` (mounts/env/egress/worktree judge) must
        // stay empty for BOTH shapes (it never inspects argv flags,
        // so `--config` cannot weaken it; pinned here anyway).
        let mut baseline_launch = launch("factory-task9-implementer-1", false);
        baseline_launch.tool_disclosure = None;
        let baseline = build_spec(&baseline_launch, "go", 600);
        assert!(
            factory_exec::spec_violations(&baseline).is_empty(),
            "{:?}",
            factory_exec::spec_violations(&baseline)
        );

        let mut pinned_launch = launch("factory-task9-implementer-1", false);
        pinned_launch.tool_disclosure = Some("catalog block".into());
        let pinned = build_spec(&pinned_launch, "go", 600);
        assert!(
            factory_exec::spec_violations(&pinned).is_empty(),
            "{:?}",
            factory_exec::spec_violations(&pinned)
        );

        // The one allowed delta: `--config <path>` in the command,
        // prompt still trailing.
        let cfg_pos = pinned.command.iter().position(|a| a == "--config");
        assert!(cfg_pos.is_some(), "pinned command carries --config");
        let cfg_pos = cfg_pos.unwrap();
        assert_eq!(pinned.command[cfg_pos + 1], DISCLOSURE_OVERLAY_PATH);
        assert_eq!(*pinned.command.last().unwrap(), "go");
        assert_eq!(pinned.command.len(), baseline.command.len() + 2);
        // Everything else is byte-identical to the baseline spec.
        assert_eq!(pinned.mounts, baseline.mounts);
        assert_eq!(pinned.env_assignments, baseline.env_assignments);
        assert_eq!(pinned.env_allowlist, baseline.env_allowlist);
        assert_eq!(pinned.cache_volumes, baseline.cache_volumes);
        assert_eq!(pinned.egress, baseline.egress);
        assert_eq!(pinned.network, baseline.network);
        // Degradation: None block ⇒ no overlay, argv = baseline.
        assert_eq!(baseline.command, omp_argv("go", 600, None, None));
        assert!(!baseline.command.iter().any(|a| a == "--config"));
    }

    #[test]
    fn build_spec_passes_skills_mount_through_and_the_gate_accepts_it() {
        // P3.10: the staged-skills mount rides the launch recipe
        // untouched through `build_spec`, and the launch gate accepts
        // exactly the shape the flow builds (ro at /skills, skills
        // class, no other class flag) — the mirror of
        // `build_spec_passes_egress_through`.
        let mut l = launch("factory-task9-planner-1", true);
        l.mounts.push(Mount {
            host: "/home/factory/factory/skills".into(),
            container: factory_exec::SKILLS_CONTAINER_PATH.into(),
            read_only: true,
            repo_store: false,
            skills: true,
        });
        let s = build_spec(&l, "go", 600);
        assert!(
            s.mounts.iter().any(|m| m.skills && m.read_only),
            "the skills mount passes through: {:?}",
            s.mounts
        );
        assert!(
            factory_exec::spec_violations(&s).is_empty(),
            "{:?}",
            factory_exec::spec_violations(&s)
        );
    }

    #[test]
    fn omp_argv_shape() {
        // Regression pin: WITHOUT a model or disclosure overlay the argv
        // is byte-identical to the pre-models/pre-disclosure shape (host
        // default, no `--model`/`--config` flag) — 17 elements, prompt
        // trailing.
        let argv = omp_argv("hello world", 600, None, None);
        assert_eq!(
            &argv[..14],
            [
                "omp",
                "-p",
                "--mode",
                "json",
                "--no-session",
                "--cwd",
                "/work",
                "--auto-approve",
                "--offline",
                "--no-rules",
                "--no-context-files",
                "--no-extensions",
                "--no-skills",
                "--no-lsp"
            ]
        );
        assert_eq!(&argv[14..16], ["--max-time", "600"]);
        // prompt is the trailing positional; no `--` separator (recon).
        assert_eq!(&argv[16..], ["hello world"]);
        assert_eq!(argv.len(), 17);
        // With the disclosure overlay: `--config <path>` rides after
        // --max-time and before the trailing prompt; the prompt stays
        // last, the fixed prefix is untouched.
        let pinned = omp_argv("hello world", 600, None, Some("/agent/disclosure.yml"));
        assert_eq!(&pinned[..16], &argv[..16]);
        assert_eq!(&pinned[16..18], ["--config", "/agent/disclosure.yml"]);
        assert_eq!(&pinned[18..], ["hello world"]);
        assert_eq!(pinned.len(), 19);

        // WITH a model: the single-arg `--model=<value>` form slots in
        // after the fixed flag block, before --max-time/prompt.
        let argv = omp_argv("hello world", 600, Some("openai/gpt-5.2"), None);
        assert_eq!(argv.len(), 18);
        assert_eq!(argv[14], "--model=openai/gpt-5.2");
        assert_eq!(&argv[15..17], ["--max-time", "600"]);
        assert_eq!(&argv[17..], ["hello world"]);
    }

    #[test]
    fn write_trace_persists_streams_and_session_header() {
        let dir =
            std::env::temp_dir().join(format!("factory-agent-trace-test-{}", std::process::id()));
        let stdout = "{\"type\":\"session\",\"id\":\"abc123\"}\n{\"type\":\"agent_end\"}\n";
        let path = write_trace(&dir, "factory-task1-planner-1", stdout, "warn: slow", &[]).unwrap();
        assert_eq!(path, dir.join("factory-task1-planner-1.trace.txt"));
        let body = std::fs::read_to_string(&path).unwrap();
        // raw stream + separator + stderr; session id in a header line.
        assert_eq!(
            body,
            format!("# omp session abc123\n{stdout}\n--- stderr ---\nwarn: slow")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_trace_redacts_inventory_and_token_before_write() {
        // 11A §6 invariant redact→write: the on-disk bytes are the
        // REDACTED body — the raw pre-redaction text never reaches disk,
        // header/stdout/stderr alike.
        let dir = std::env::temp_dir().join(format!(
            "factory-agent-trace-redact-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let token = format!("ghp_{}", "taskmintedlaunchcopy01");
        let bot_secret = format!("discord-bot-secret-value-{}", "42");
        let stdout = format!(
            "{{\"type\":\"session\",\"id\":\"sess-9\"}}\n{{\"note\":\"pushed with {token}; DISCORD_BOT_TOKEN={bot_secret} in env dump\"}}\n"
        );
        let stderr = format!("auth retry with {token}");
        let redactions: Vec<(&str, &str)> = vec![
            ("task_token", token.as_str()),
            ("DISCORD_BOT_TOKEN", bot_secret.as_str()),
        ];
        let path = write_trace(
            &dir,
            "factory-task2-implementer-1",
            &stdout,
            &stderr,
            &redactions,
        )
        .unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(!body.contains(&token), "raw token on disk: {body}");
        assert!(!body.contains(&bot_secret), "raw secret on disk: {body}");
        assert!(body.contains("[redacted:task_token]"), "{body}");
        assert!(body.contains("[redacted:DISCORD_BOT_TOKEN]"), "{body}");
        // Non-secret structure survives: session header and separator.
        assert!(body.contains("# omp session sess-9"), "header: {body}");
        assert!(body.contains("--- stderr ---"), "separator: {body}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn event(ev: serde_json::Value) -> String {
        format!("{ev}\n")
    }

    fn assistant_end(stop: &str, texts: &[&str]) -> serde_json::Value {
        let content: Vec<serde_json::Value> = texts
            .iter()
            .map(|t| serde_json::json!({"type": "text", "text": t}))
            .collect();
        serde_json::json!({"type": "message_end", "message": {"role": "assistant", "content": content, "stopReason": stop}})
    }

    #[test]
    fn parse_run_output_success_stream_yields_final_text() {
        // Recon-shaped capture: session, prompt, tool round (assistant
        // toolUse turn), user message_end, final assistant turn, agent_end.
        let stdout = event(serde_json::json!({"type": "session", "id": "sess-1"}))
            + &event(serde_json::json!({"type": "agent_start"}))
            + &event(assistant_end("toolUse", &["looking around"]))
            + &event(
                serde_json::json!({"type": "message_end", "message": {"role": "user", "content": [{"type": "text", "text": "tool result"}]}}),
            )
            + &event(assistant_end(
                "stop",
                &["verdict preamble", "```json\n{\"status\":\"plan\"}\n```"],
            ));
        let text = parse_run_output(&stdout, "").unwrap();
        assert_eq!(
            text,
            "verdict preamble\n```json\n{\"status\":\"plan\"}\n```"
        );
        // end-to-end: the stream gate feeds the verdict parser.
        assert_eq!(parse_planner(&text).unwrap().status, "plan");
    }

    #[test]
    fn parse_run_output_last_assistant_wins() {
        let stdout = event(assistant_end("stop", &["first"]))
            + &event(
                serde_json::json!({"type": "message_end", "message": {"role": "user", "content": []}}),
            )
            + &event(assistant_end("stop", &["second"]));
        assert_eq!(parse_run_output(&stdout, "").unwrap(), "second");
    }

    #[test]
    fn parse_run_output_aborted_stopreason_is_parse_error() {
        let stdout = event(serde_json::json!({"type": "session", "id": "s"}))
            + &event(assistant_end("aborted", &["half a thought"]));
        let err = parse_run_output(&stdout, "").unwrap_err();
        assert!(matches!(err, RuntimeError::Parse(_)), "{err}");
        assert!(err.to_string().contains("stopReason=aborted"), "{err}");
    }

    #[test]
    fn parse_run_output_requires_assistant_message_end() {
        let stdout = event(serde_json::json!({"type": "agent_start"}))
            + &event(
                serde_json::json!({"type": "message_end", "message": {"role": "user", "content": []}}),
            )
            + "not json at all\n";
        let err = parse_run_output(&stdout, "provider exploded\n").unwrap_err();
        assert!(matches!(err, RuntimeError::Parse(_)), "{err}");
        assert!(err.to_string().contains("provider exploded"), "{err}");
    }

    #[test]
    fn parse_run_output_joins_text_items_and_ignores_non_text() {
        let ev = serde_json::json!({"type": "message_end", "message": {"role": "assistant", "stopReason": "stop",
            "content": [{"type": "thinking", "thinking": "hmm"}, {"type": "text", "text": "a"}, {"type": "toolCall", "name": "read"}, {"type": "text", "text": "b"}]}});
        assert_eq!(parse_run_output(&event(ev), "").unwrap(), "a\nb");
    }

    #[test]
    fn run_usage_sums_total_tokens_across_events() {
        // omp nests usage inside message on message_end; top-level usage
        // is accepted too (any event carrying usage counts).
        let stdout = event(serde_json::json!({
            "type": "message_end",
            "message": {"role": "assistant", "usage": {"totalTokens": 1200, "input": 900, "output": 300}},
        })) + &event(serde_json::json!({
            "type": "turn_end", "usage": {"totalTokens": 55},
        }));
        assert_eq!(
            extract_run_usage(&stdout),
            RunUsage {
                tokens: 1255,
                tool_calls: 0
            }
        );
    }

    #[test]
    fn run_usage_falls_back_to_component_fields() {
        // No totalTokens: sum input+output+cacheRead+cacheWrite; a missing
        // component counts as zero, never as a totalTokens hit.
        let stdout = event(serde_json::json!({
            "type": "message_end",
            "usage": {"input": 100, "output": 40, "cacheRead": 8000, "cacheWrite": 12},
        }));
        assert_eq!(
            extract_run_usage(&stdout),
            RunUsage {
                tokens: 8152,
                tool_calls: 0
            }
        );
        let partial = event(serde_json::json!({"type": "x", "usage": {"input": 7}}));
        assert_eq!(extract_run_usage(&partial).tokens, 7);
    }

    #[test]
    fn run_usage_absent_usage_and_garbage_lines_are_zero() {
        // Never fail over accounting: no usage anywhere, plus a non-JSON
        // line, yields zeros.
        let stdout = event(serde_json::json!({"type": "session", "id": "s"}))
            + "not json at all\n"
            + &event(assistant_end("stop", &["done"]))
            + &event(serde_json::json!({"type": "agent_end"}));
        assert_eq!(extract_run_usage(&stdout), RunUsage::default());
        assert_eq!(extract_run_usage(""), RunUsage::default());
    }

    #[test]
    fn run_usage_counts_tool_execution_starts() {
        let stdout = event(serde_json::json!({"type": "tool_execution_start", "toolName": "read"}))
            + &event(serde_json::json!({"type": "tool_execution_end", "toolName": "read"}))
            + &event(serde_json::json!({"type": "tool_execution_start", "toolName": "bash"}))
            + &event(serde_json::json!({"type": "tool_execution_end", "toolName": "bash"}))
            + &event(serde_json::json!({
                "type": "message_end",
                "usage": {"totalTokens": 10},
            }));
        // start and end describe the same call: counts once per call,
        // not twice.
        assert_eq!(
            extract_run_usage(&stdout),
            RunUsage {
                tokens: 10,
                tool_calls: 2
            }
        );
    }

    #[test]
    fn run_usage_counts_ends_when_no_starts_present() {
        // A stream truncated after the ends still counts the calls.
        let stdout = event(serde_json::json!({"type": "tool_execution_end", "toolName": "read"}))
            + &event(serde_json::json!({"type": "message_end"}));
        assert_eq!(
            extract_run_usage(&stdout),
            RunUsage {
                tokens: 0,
                tool_calls: 1
            }
        );
    }

    #[test]
    fn with_user_agents_md_prepends_context_and_keeps_prompt_verbatim() {
        let out = with_user_agents_md(
            "DO THE TASK",
            Some("# User-level agent context\n\nstorage rules"),
        );
        assert!(out.starts_with("## User context (host AGENTS.md)"), "{out}");
        assert!(out.contains("# User-level agent context"), "{out}");
        assert!(out.contains("storage rules"), "{out}");
        assert!(out.ends_with("---\n\nDO THE TASK"), "{out}");
    }

    #[test]
    fn with_user_agents_md_without_context_is_identity() {
        for ctx in [None, Some(""), Some("   \n ")] {
            assert_eq!(with_user_agents_md("DO THE TASK", ctx), "DO THE TASK");
        }
    }

    #[test]
    fn tool_disclosure_block_budget() {
        // The shipped catalog (prompts/tool-disclosure.md) stays a
        // SHORT list: <= 800 estimated tokens (bytes/4 — the documented
        // approximation), every current Trilium tool named, the on-demand
        // protocol present, and NO inlined JSON-schema text. include_str!
        // makes the build fail if the artifact vanishes.
        const CATALOG: &str = include_str!("../../../prompts/tool-disclosure.md");
        assert!(
            CATALOG.len() / 4 <= 800,
            "catalog over budget: {} bytes ~= {} est tokens",
            CATALOG.len(),
            CATALOG.len() / 4
        );
        // Every tool of the staged Trilium surface (23 at pin time) is
        // listed by its full device name.
        const TRILIUM_TOOLS: [&str; 23] = [
            "append_to_note",
            "clone_note",
            "create_note",
            "delete_attribute",
            "delete_note",
            "edit_note_content",
            "get_attachment",
            "get_attachment_content",
            "get_attribute",
            "get_attributes",
            "get_child_notes",
            "get_help_toc",
            "get_note",
            "get_note_content",
            "get_subtree",
            "load_skill",
            "move_note",
            "rename_note",
            "search_help",
            "search_icons",
            "search_notes",
            "set_attribute",
            "set_note_content",
        ];
        for tool in TRILIUM_TOOLS {
            assert!(
                CATALOG.contains(&format!("mcp__trilium_{tool}")),
                "catalog misses staged tool mcp__trilium_{tool}"
            );
        }
        // The on-demand protocol: docs and dispatch both ride the same
        // xd:// device path.
        assert!(
            CATALOG.contains("read xd://mcp__trilium_"),
            "read protocol line missing"
        );
        assert!(
            CATALOG.contains("write xd://mcp__trilium_"),
            "write protocol line missing"
        );
        // No schema text inlined — the whole point of disclosure.
        assert!(!CATALOG.contains("inputSchema"), "schema text inlined");
        assert!(
            !CATALOG.contains("\"type\": \"object\""),
            "schema text inlined"
        );
    }

    #[test]
    fn tool_disclosure_growth_100_tools() {
        // The talk's 100+-tool world: the catalog's initial-context cost
        // is fixed scaffold + ONE line per tool. Pins the marginal cost —
        // an added integration costs <= 24 estimated tokens (one catalog
        // line), never a schema.
        const CATALOG: &str = include_str!("../../../prompts/tool-disclosure.md");
        let entries: Vec<&str> = CATALOG
            .lines()
            .filter(|l| l.starts_with("- `mcp__"))
            .collect();
        assert!(
            entries.len() >= 23,
            "the shipped catalog lists the current surface"
        );
        let max_entry = entries
            .iter()
            .map(|l| l.len())
            .max()
            .expect("entries non-empty");
        // 24 estimated tokens x 4 bytes/token: the per-tool line budget.
        assert!(max_entry <= 96, "entry line over budget: {max_entry} bytes");
        // Synthetic 100-tool catalog in the shipped entry format: the
        // marginal bytes per added tool are one worst-case line.
        let entry_bytes: usize = entries.iter().map(|l| l.len() + 1).sum();
        let scaffold = CATALOG.len() - entry_bytes;
        let synthetic_100 = scaffold + 100 * (max_entry + 1);
        let per_added_tool = (synthetic_100 - scaffold) / 100 / 4;
        assert!(
            per_added_tool <= 24,
            "growth over 24 est tokens/tool: {per_added_tool}"
        );
    }

    #[test]
    fn with_tool_disclosure_prepends_block_and_degrades_to_identity() {
        // Degradation (the safety invariant): None/blank returns the
        // prompt unchanged — mirrors with_user_agents_md.
        for ctx in [None, Some(""), Some("   \n ")] {
            assert_eq!(with_tool_disclosure("DO THE TASK", ctx), "DO THE TASK");
        }
        let out = with_tool_disclosure("DO THE TASK", Some("DISCLOSURE BLOCK"));
        assert!(out.starts_with("DISCLOSURE BLOCK"), "{out}");
        assert!(out.ends_with("---\n\nDO THE TASK"), "{out}");
        // Composition order pinned: run_role applies the disclosure
        // INSIDE the user-context wrap, so the final prompt reads
        // [user AGENTS.md] --- [tool disclosure] --- [role prompt].
        let composed = with_user_agents_md(
            &with_tool_disclosure("ROLE PROMPT", Some("DISCLOSURE BLOCK")),
            Some("USER CTX"),
        );
        let user = composed.find("USER CTX").expect("user ctx");
        let disc = composed.find("DISCLOSURE BLOCK").expect("block");
        let role = composed.find("ROLE PROMPT").expect("role");
        assert!(user < disc && disc < role, "order: {composed}");
    }

    #[test]
    fn user_context_read_is_optional_never_fatal() {
        // Missing file -> None (the run proceeds unprefixed); a real file
        // -> its content verbatim.
        let dir =
            std::env::temp_dir().join(format!("factory-agent-{}-agentsmd", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        assert_eq!(
            load_user_agents_md(&dir.join("absent.md")),
            None,
            "a missing AGENTS.md must not fail the run"
        );
        let file = dir.join("AGENTS.md");
        std::fs::write(&file, "ctx").expect("write");
        assert_eq!(load_user_agents_md(&file).as_deref(), Some("ctx"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trilium_token_from_mcp_json_reads_only_the_trilium_header() {
        let host = r#"{"mcpServers":{"github":{"env":{"GITHUB_PERSONAL_ACCESS_TOKEN":"ghp_secret"}},"trilium":{"type":"http","url":"http://192.168.0.172:8080/mcp","headers":{"Authorization":"tok123"}}}}"#;
        assert_eq!(
            trilium_token_from_mcp_json(host).as_deref(),
            Some("tok123"),
            "the redaction inventory gets the trilium Authorization value"
        );
        assert_eq!(trilium_token_from_mcp_json("{}"), None);
        assert_eq!(trilium_token_from_mcp_json("not json"), None);
        assert_eq!(
            trilium_token_from_mcp_json(r#"{"mcpServers":{"trilium":{"type":"http"}}}"#),
            None,
            "a trilium entry without headers contributes no token"
        );
    }

    fn agent_result(status: RunStatus, tokens: u64) -> AgentResult {
        AgentResult {
            run_id: "run".into(),
            status,
            output: String::new(),
            tool_trace_path: String::new(),
            artifacts: Vec::new(),
            usage: RunUsage {
                tokens,
                tool_calls: 0,
            },
        }
    }

    #[test]
    fn omp_argv_with_model_pins_the_single_arg_form() {
        // The `--model=<value>` single-arg form (verified against omp
        // v19.0.1): a registry value beginning with `-` can never be
        // parsed as a separate flag. Placed after the fixed flag block,
        // before the --max-time/prompt positionals.
        let argv = omp_argv("hello world", 600, Some("openai/gpt-5.2"), None);
        let model_at = argv
            .iter()
            .position(|a| a == "--model=openai/gpt-5.2")
            .expect("the model flag is present");
        let max_at = argv.iter().position(|a| a == "--max-time").unwrap();
        assert!(model_at < max_at, "the model flag precedes --max-time");
        assert_eq!(argv.last().unwrap(), "hello world", "prompt still trailing");
        // Without a model: byte-identical to the no-flag shape — no
        // --model element at all, everything else in place.
        let bare = omp_argv("hello world", 600, None, None);
        assert!(!bare.iter().any(|a| a.starts_with("--model")));
        assert_eq!(
            bare,
            omp_argv("hello world", 600, None, None),
            "the None model is the host-default argv"
        );
    }

    #[test]
    fn build_spec_passes_only_the_chain_primary_to_argv() {
        // Only the FIRST model of the chain reaches argv; the chain is
        // the adapter's runtime business (the failover loop clones the
        // launch per attempt with the attempt's model alone).
        let mut l = launch("factory-task7-implementer-1", false);
        l.models = vec!["primary-model".into(), "fallback-model".into()];
        let s = build_spec(&l, "do the thing", 900);
        assert!(
            s.command.contains(&"--model=primary-model".to_string()),
            "{:?}",
            s.command
        );
        assert!(
            !s.command.iter().any(|a| a.contains("fallback-model")),
            "the chain beyond the primary never rides argv: {:?}",
            s.command
        );
        // Empty chain: no --model flag at all (today's shape).
        let mut l = launch("factory-task7-implementer-1", false);
        l.models = Vec::new();
        let s = build_spec(&l, "do the thing", 900);
        assert!(
            !s.command.iter().any(|a| a.starts_with("--model")),
            "{:?}",
            s.command
        );
    }

    #[test]
    fn drive_model_chain_empty_chain_is_one_host_default_attempt() {
        let mut seen = Vec::new();
        let out = drive_model_chain(&[], |model| {
            seen.push(model.map(str::to_string));
            AttemptOutcome::Finished(agent_result(RunStatus::Completed, 10))
        })
        .unwrap();
        assert_eq!(seen, vec![None::<String>], "exactly one attempt, no model");
        assert_eq!(out.usage.tokens, 10);
        assert_eq!(out.status, RunStatus::Completed);
    }

    #[test]
    fn drive_model_chain_finished_first_attempt_stops() {
        let mut seen = Vec::new();
        let out = drive_model_chain(&["a".to_string(), "b".to_string()], |model| {
            seen.push(model.map(str::to_string));
            AttemptOutcome::Finished(agent_result(RunStatus::Completed, 5))
        })
        .unwrap();
        assert_eq!(seen, vec![Some("a".to_string())], "declared order");
        assert_eq!(out.usage.tokens, 5);
    }

    #[test]
    fn drive_model_chain_provider_failed_advances_with_summed_usage() {
        let mut seen = Vec::new();
        let out = drive_model_chain(&["a".to_string(), "b".to_string()], |model| {
            seen.push(model.map(str::to_string));
            match seen.len() {
                1 => AttemptOutcome::ProviderFailed(agent_result(RunStatus::Failed, 100)),
                _ => AttemptOutcome::Finished(agent_result(RunStatus::Completed, 7)),
            }
        })
        .unwrap();
        assert_eq!(
            seen,
            vec![Some("a".to_string()), Some("b".to_string())],
            "a non-zero exit advances the chain"
        );
        assert_eq!(out.status, RunStatus::Completed);
        assert_eq!(
            out.usage.tokens, 107,
            "the failed attempt's tokens count (12A §10 budget accounting)"
        );
    }

    #[test]
    fn drive_model_chain_parse_failed_stops_and_surfaces() {
        // Exit 0 with a gated stream is a MODEL-BEHAVIOR failure: the
        // chain ends and the Err surfaces — the flow's existing recovery
        // machinery owns it, never a retry on another model.
        let mut seen = Vec::new();
        let err = drive_model_chain(&["a".to_string(), "b".to_string()], |model| {
            seen.push(model.map(str::to_string));
            AttemptOutcome::ParseFailed(RuntimeError::Parse("gated".into()))
        })
        .unwrap_err();
        assert_eq!(seen.len(), 1, "a parse failure never retries");
        assert!(matches!(err, RuntimeError::Parse(_)), "{err}");
    }

    #[test]
    fn drive_model_chain_exhaustion_returns_last_failed_with_summed_usage() {
        let mut seen = Vec::new();
        let out = drive_model_chain(&["a".to_string(), "b".to_string()], |model| {
            seen.push(model.map(str::to_string));
            AttemptOutcome::ProviderFailed(agent_result(RunStatus::Failed, 10))
        })
        .unwrap();
        assert_eq!(seen.len(), 2, "every model in the chain was tried");
        assert_eq!(out.status, RunStatus::Failed);
        assert_eq!(out.usage.tokens, 20, "both attempts' tokens count");
    }

    #[test]
    fn drive_model_chain_launch_exhaustion_names_the_tried_models() {
        let err = drive_model_chain(&["a".to_string(), "b".to_string()], |_| {
            AttemptOutcome::LaunchFailed(RuntimeError::Launch("docker died".into()))
        })
        .unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, RuntimeError::Launch(_)), "{err}");
        assert!(msg.contains("docker died"), "{err}");
        assert!(
            msg.contains('a') && msg.contains('b'),
            "names the tried models: {err}"
        );
    }

    #[test]
    fn drive_model_chain_launch_failure_advances_and_later_success_returns() {
        // Launch errors are provider-class: they advance the chain.
        let mut seen = Vec::new();
        let out = drive_model_chain(&["a".to_string(), "b".to_string()], |model| {
            seen.push(model.map(str::to_string));
            match seen.len() {
                1 => AttemptOutcome::LaunchFailed(RuntimeError::Launch("boom".into())),
                _ => AttemptOutcome::Finished(agent_result(RunStatus::Completed, 3)),
            }
        })
        .unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(out.status, RunStatus::Completed);
        assert_eq!(out.usage.tokens, 3);
    }

    #[test]
    fn drive_model_chain_last_failure_class_decides_exhaustion() {
        // ProviderFailed then LaunchFailed: the LAST attempt was a
        // launch error -> Err naming the models, even though an earlier
        // attempt produced a Failed result.
        let mut n = 0;
        let err = drive_model_chain(&["a".to_string(), "b".to_string()], |_| {
            n += 1;
            if n == 1 {
                AttemptOutcome::ProviderFailed(agent_result(RunStatus::Failed, 5))
            } else {
                AttemptOutcome::LaunchFailed(RuntimeError::Launch("boom".into()))
            }
        })
        .unwrap_err();
        assert!(matches!(err, RuntimeError::Launch(_)), "{err}");
        // The reverse order: the last attempt's Failed result wins.
        let mut n = 0;
        let out = drive_model_chain(&["a".to_string(), "b".to_string()], |_| {
            n += 1;
            if n == 1 {
                AttemptOutcome::LaunchFailed(RuntimeError::Launch("boom".into()))
            } else {
                AttemptOutcome::ProviderFailed(agent_result(RunStatus::Failed, 5))
            }
        })
        .unwrap();
        assert_eq!(out.status, RunStatus::Failed);
        assert_eq!(out.usage.tokens, 5, "the launch failure burned nothing");
    }

    #[test]
    fn drive_model_chain_empty_chain_launch_error_is_bare() {
        // Byte-identical to today: no chain, no "tried models" suffix.
        let err = drive_model_chain(&[], |_| {
            AttemptOutcome::LaunchFailed(RuntimeError::Launch("boom".into()))
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "launch failed: boom");
    }
    #[test]
    fn attempt_container_name_suffixes_from_the_second_attempt() {
        // The first attempt keeps the launch's base name; every later
        // attempt gets the `-m<attempt>` suffix (trace stem uniqueness,
        // clean cancel handles, no name the previous --rm reap still holds).
        assert_eq!(
            attempt_container_name("factory-task7-implementer-1", 1),
            "factory-task7-implementer-1"
        );
        assert_eq!(
            attempt_container_name("factory-task7-implementer-1", 2),
            "factory-task7-implementer-1-m2"
        );
        assert_eq!(
            attempt_container_name("factory-task7-implementer-1", 3),
            "factory-task7-implementer-1-m3"
        );
    }
}
