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

use factory_exec::{CacheVolume, DockerSandbox, ExecError, Mount, NetworkPolicy, TaskSpec};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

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
    /// `factory-task<id>-<role>-<seq>`; doubles as the trace file stem.
    pub container_name: String,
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
/// prompt + tools only — no host or repo settings can steer a role;
/// `--max-time` caps session wall time. The prompt is the trailing
/// positional and needs no `--` separator (verified). This function is
/// the single source for the argv shape; `build_spec` and the parsers
/// must not depend on its specifics.
pub fn omp_argv(prompt: &str, timeout_secs: u64) -> Vec<String> {
    vec![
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
        "--max-time".into(),
        timeout_secs.to_string(),
        prompt.into(),
    ]
}

/// Minimal env every task container gets (recon-verified): the
/// runner-image PATH (cargo lives in `/usr/local/cargo/bin`), `HOME=/tmp`
/// (writable, no host home mounted), and `PI_CODING_AGENT_DIR=/agent` —
/// omp's state dir relocated wholesale. The auth files (host `config.yml`
/// and `models.yml`) are mounted read-only inside `/agent`, which must stay
/// a writable dir for omp's `agent.db`; that mount is the flow's business.
pub const DEFAULT_ENV: &[(&str, &str)] = &[
    (
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/cargo/bin",
    ),
    ("HOME", "/tmp"),
    ("PI_CODING_AGENT_DIR", "/agent"),
];

/// Pure spec assembly (docker never touched): worktree mount rw|ro per
/// role, extra mounts and cache volumes passed through untouched, and the
/// env gated to exactly the assignment names — `DEFAULT_ENV` first, launch
/// assignments overriding by name. `factory-exec::spec_violations` still
/// runs at `DockerSandbox::run`, so a forbidden mount or credential-shaped
/// name fails the launch here too. `task_id` is recovered from the
/// `factory-task<id>-…` convention purely for labeling.
pub fn build_spec(launch: &OmpLaunch, prompt: &str, timeout_secs: u64) -> TaskSpec {
    let mut env_assignments: Vec<(String, String)> = DEFAULT_ENV
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    for (name, value) in &launch.env_assignments {
        match env_assignments.iter_mut().find(|(n, _)| n == name) {
            Some(slot) => slot.1 = value.clone(),
            None => env_assignments.push((name.clone(), value.clone())),
        }
    }
    let env_allowlist = env_assignments.iter().map(|(k, _)| k.clone()).collect();
    TaskSpec {
        task_id: task_id_from_container_name(&launch.container_name),
        runner_image: launch.runner_image.clone(),
        worktree: launch.worktree.clone(),
        network: launch.network,
        env_allowlist,
        mounts: launch.mounts.clone(),
        cache_volumes: launch.cache_volumes.clone(),
        container_name: launch.container_name.clone(),
        worktree_readonly: launch.worktree_readonly,
        command: omp_argv(prompt, timeout_secs),
        env_assignments,
    }
}

fn task_id_from_container_name(name: &str) -> u64 {
    name.strip_prefix("factory-task")
        .and_then(|rest| rest.split('-').next())
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0)
}

/// Runs roles as omp headless inside runner containers and persists every
/// run's raw trace next to the flow's other artifacts.
pub struct OmpAdapter {
    pub sandbox: DockerSandbox,
    pub traces_dir: PathBuf,
}

impl OmpAdapter {
    pub fn new(sandbox: DockerSandbox, traces_dir: PathBuf) -> Self {
        Self {
            sandbox,
            traces_dir,
        }
    }

    /// Launches omp on `prompt_text` per `launch`, persists the raw trace
    /// *before* interpreting anything, then gates the run on its event
    /// stream (`parse_run_output`) so `AgentResult.output` is the final
    /// assistant text — the verdict source for `parse_planner` /
    /// `parse_implementer`. A run whose stream is missing or gated out
    /// (`stopReason != stop`, e.g. timeout-killed "aborted") is a Parse
    /// failure even when the container exited 0; a non-zero exit is
    /// `Failed` with the raw stdout kept for triage.
    pub fn run_role(
        &self,
        launch: &OmpLaunch,
        prompt_text: &str,
        timeout_secs: u64,
    ) -> Result<AgentResult, RuntimeError> {
        let spec = build_spec(launch, prompt_text, timeout_secs);
        let exec = DockerSandbox::run(&spec, None).map_err(|e| match e {
            ExecError::SpecViolations(v) => RuntimeError::Launch(format!("launch rejected: {v:?}")),
            ExecError::Docker(d) => RuntimeError::Launch(d),
        })?;
        let trace_path = write_trace(
            &self.traces_dir,
            &launch.container_name,
            &exec.stdout,
            &exec.stderr,
        )?;
        // Accounting comes from the same captured stdout the trace was
        // just built from — the run is never re-executed for it, and a
        // failed run still reports what it burned.
        let usage = extract_run_usage(&exec.stdout);
        if exec.exit_code != 0 {
            return Ok(AgentResult {
                run_id: launch.container_name.clone(),
                status: RunStatus::Failed,
                output: exec.stdout,
                tool_trace_path: trace_path.to_string_lossy().into_owned(),
                artifacts: Vec::new(),
                usage,
            });
        }
        let final_text = parse_run_output(&exec.stdout, &exec.stderr)?;
        Ok(AgentResult {
            run_id: launch.container_name.clone(),
            status: RunStatus::Completed,
            output: final_text,
            tool_trace_path: trace_path.to_string_lossy().into_owned(),
            artifacts: Vec::new(),
            usage,
        })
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
/// Trace files stay raw; secret redaction lands in M4.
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
/// as the raw event stream plus stderr under a separator, with the omp
/// session id in a header line when the stream carried one; returns the
/// path. Raw for M1 — redaction lands in M4. A trace that cannot be
/// written fails the run: the trace is a mandated artifact, not a
/// best-effort side effect.
fn write_trace(
    traces_dir: &Path,
    container_name: &str,
    stdout: &str,
    stderr: &str,
) -> Result<PathBuf, RuntimeError> {
    std::fs::create_dir_all(traces_dir)
        .map_err(|e| RuntimeError::Launch(format!("traces dir {}: {e}", traces_dir.display())))?;
    let path = traces_dir.join(format!("{container_name}.trace.txt"));
    let header = omp_session_id(stdout)
        .map(|id| format!("# omp session {id}\n"))
        .unwrap_or_default();
    let body = format!("{header}{stdout}\n--- stderr ---\n{stderr}");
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
    pub summary: Option<String>,
    pub scope_paths: Option<Vec<String>>,
    pub protected_path_decls: Option<Vec<String>>,
    pub acceptance_criteria: Option<Vec<String>>,
}

/// Parsed implementer verdict; `status` is `"done"` or `"blocked"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImplementerVerdict {
    pub status: String,
    pub summary: Option<String>,
    pub evidence: Option<String>,
    pub risk: Option<String>,
    pub how_to_revert: Option<String>,
}

pub fn parse_planner(text: &str) -> Result<PlannerVerdict, RuntimeError> {
    let value = extract_verdict_json(text)?;
    let verdict: PlannerVerdict = serde_json::from_value(value)
        .map_err(|e| RuntimeError::Parse(format!("planner verdict: {e}")))?;
    match verdict.status.as_str() {
        "plan" | "ask" => Ok(verdict),
        other => Err(RuntimeError::Parse(format!(
            "planner status {other:?} is not plan|ask"
        ))),
    }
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
            }],
            env_assignments: vec![("GIT_TERMINAL_PROMPT".into(), "0".into())],
            cache_volumes: vec![CacheVolume {
                name: "cargo-registry-discordmod".into(),
                container: "/usr/local/cargo/registry".into(),
            }],
            network: NetworkPolicy::GithubOnly,
            container_name: container_name.into(),
        }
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
            \"summary\":\"## Plan\\nstep 1\",\"scope_paths\":[\"src/**\"],\
            \"protected_path_decls\":[\"Makefile\"],\"acceptance_criteria\":[\"cargo test green\"],\
            \"extra_model_field\":\"ignored\"}\n```";
        let v = parse_planner(text).unwrap();
        assert_eq!(
            v,
            PlannerVerdict {
                status: "plan".into(),
                questions: vec![],
                tier: Some("tier2".into()),
                summary: Some("## Plan\nstep 1".into()),
                scope_paths: Some(vec!["src/**".into()]),
                protected_path_decls: Some(vec!["Makefile".into()]),
                acceptance_criteria: Some(vec!["cargo test green".into()]),
            }
        );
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
    fn build_spec_golden() {
        let l = launch("factory-task7-implementer-1", false);
        let s = build_spec(&l, "do the thing", 900);
        assert_eq!(s.task_id, 7);
        assert_eq!(s.runner_image, "factory-runner-rust:local");
        assert_eq!(s.container_name, "factory-task7-implementer-1");
        assert_eq!(s.worktree, PathBuf::from("/worktrees/discordmod/7"));
        assert!(!s.worktree_readonly);
        assert_eq!(s.network, NetworkPolicy::GithubOnly);
        assert_eq!(s.command, omp_argv("do the thing", 900));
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
    fn omp_argv_shape() {
        let argv = omp_argv("hello world", 600);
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
    }

    #[test]
    fn write_trace_persists_streams_and_session_header() {
        let dir =
            std::env::temp_dir().join(format!("factory-agent-trace-test-{}", std::process::id()));
        let stdout = "{\"type\":\"session\",\"id\":\"abc123\"}\n{\"type\":\"agent_end\"}\n";
        let path = write_trace(&dir, "factory-task1-planner-1", stdout, "warn: slow").unwrap();
        assert_eq!(path, dir.join("factory-task1-planner-1.trace.txt"));
        let body = std::fs::read_to_string(&path).unwrap();
        // raw stream + separator + stderr; session id in a header line.
        assert_eq!(
            body,
            format!("# omp session abc123\n{stdout}\n--- stderr ---\nwarn: slow")
        );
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
}
