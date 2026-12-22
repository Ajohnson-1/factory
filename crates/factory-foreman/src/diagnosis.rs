//! The diagnosis layer boundary (15A §3.3, P1): one bounded, read-only
//! omp investigation per episode, behind a swappable trait.
//!
//! [`DiagnosisRunner`] is the seam (the factory-discord `DiscordClient`
//! discipline): the watcher's tick builds a [`DiagnosisContext`] (the
//! episode's store export) and the runner turns it into a verdict. The
//! production implementation [`OmpDiagnosisRunner`] launches a sibling
//! container with the foreman-pinned [`TaskSpec`] shape (15A §8: no
//! worktree, no repo mounts, `github_only` network, github baseline +
//! exactly one `runtime_llm` egress from `FACTORY_LLM_API_BASE`, no token
//! file, env scrubbed to the standing allowlist, `spec_violations` gated
//! before launch), writes the REDACTED trace before it interprets
//! anything (the `OmpAdapter::run_role` discipline), and parses the
//! verdict through [`crate::verdict::parse_foreman`]. Tests swap in a fake
//! runner; nothing here needs docker to be tested.
//!
//! ## Episode-context bounds (documented decision)
//!
//! The context export is bounded so one episode can never hand the model
//! an unbounded dump: the event log is exported OLDEST-FIRST (the order
//! the store replays) with a per-task bound of [`EVENT_LOG_BOUND`] events
//! — the OLDEST events are kept and the omission is marked, because the
//! observation details and escalation summaries beside the log already
//! carry the recent state; every event line, escalation summary, run
//! detail, and observation detail carries its own char cap; and the whole
//! context is capped at [`CONTEXT_CHAR_CAP`] chars (whole task sections
//! are dropped, last first, with a marker).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use factory_core::budget::Usage;
use factory_exec::{DockerSandbox, EgressDest, EgressSource, Mount, NetworkPolicy, TaskSpec};
use factory_store::{ForemanObservation, Store, StoreError};
use serde_json::Value;

use crate::verdict;

/// Per-task event-log bound: the oldest this many events are exported
/// (oldest-first preserved); a longer log is truncated with an explicit
/// omission marker (module docs).
pub const EVENT_LOG_BOUND: usize = 200;
/// One exported event line (the serialized event JSON) caps here.
pub const EVENT_LINE_CAP: usize = 1_500;
/// One task's whole context section caps here.
pub const TASK_SECTION_CAP: usize = 30_000;
/// The latest escalation summary caps here.
pub const ESCALATION_SUMMARY_CAP: usize = 2_000;
/// One run row's detail excerpt caps here.
pub const RUN_DETAIL_CAP: usize = 300;
/// One observation detail caps here.
pub const OBSERVATION_DETAIL_CAP: usize = 500;
/// The whole episode context caps here (task sections dropped, last
/// first, past the bound).
pub const CONTEXT_CHAR_CAP: usize = 200_000;

/// Default runner image when `FACTORY_FOREMAN_RUNNER_IMAGE` is unset —
/// the same omp runner the task roles use (the image ENTRYPOINT is `omp`).
pub const DEFAULT_RUNNER_IMAGE: &str = "factory-runner-rust:local";
/// Default per-run wall budget (`omp --max-time`, 15A §10): 15 minutes —
/// a bounded read-only investigation, not a work session.
pub const DEFAULT_DIAG_TIMEOUT_SECS: u64 = 900;

/// Everything one diagnosis run needs, built watcher-side from the store:
/// the episode's identity (for the record) plus the full context export
/// the runner hands the model. The runner never reads the store itself —
/// the export crosses the boundary, not the connection.
#[derive(Debug, Clone)]
pub struct DiagnosisContext {
    /// The PROVISIONAL episode id (`obs:<signature>`) the diagnosis is
    /// recorded against; finalization may packet from a different
    /// (verdict `cluster_key`) episode.
    pub episode_id: u64,
    /// The provisional cluster key (`obs:<signature>`).
    pub cluster_key: String,
    /// The observation signature grouping this candidate.
    pub signature: String,
    /// The candidate's task ids (sorted, deduped).
    pub task_ids: Vec<u64>,
    /// The episode-context export (bounds in the module docs). The
    /// production runner prepends the `prompts/foreman.md` role spec.
    pub prompt: String,
}

/// A successful diagnosis run: the parsed verdict, the full
/// [`Usage`] accounting (budget shape, stored verbatim in
/// `foreman_diagnoses.usage`), and the redacted trace path.
#[derive(Debug, Clone)]
pub struct DiagnosisOutcome {
    pub verdict: verdict::ForemanVerdict,
    pub usage: Usage,
    pub trace_path: Option<String>,
}

/// A failed diagnosis run (docker error, non-zero exit, stream gate, or
/// verdict parse): the error text for the failed-diagnosis record
/// (`{"ok":false,"error":…}` with zero usage — the pinned failed shape)
/// and the redacted trace path when a trace was written before the
/// failure (the trace is written BEFORE interpretation, so a parse
/// failure still carries its trace).
#[derive(Debug, Clone)]
pub struct DiagnosisFailure {
    pub error: String,
    pub trace_path: Option<String>,
}

impl DiagnosisFailure {
    pub fn new(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            trace_path: None,
        }
    }
}

/// The one interface the watcher's tick knows about diagnosis runtimes
/// (the swappable seam): prompt/context in, verdict + usage + trace out.
pub trait DiagnosisRunner {
    fn diagnose(&self, ctx: &DiagnosisContext) -> Result<DiagnosisOutcome, DiagnosisFailure>;
}

/// The production runner: one-shot omp containers with the foreman-pinned
/// spec shape. Built watcher-side from the env ladder ([`Self::from_env`]);
/// the run counter names the containers `factory-foreman-diag-<n>` (the
/// sequence is process-local; `--rm` owns cleanup, a daemon-restarted
/// leftover name is the only collision path).
pub struct OmpDiagnosisRunner {
    pub traces_dir: PathBuf,
    pub runner_image: String,
    pub timeout_secs: u64,
    pub prompts_dir: PathBuf,
    /// `host[:port]` of the runtime model endpoint (from
    /// `FACTORY_LLM_API_BASE`, scheme/path stripped) — the ONE
    /// `runtime_llm` egress destination of every diagnosis launch.
    pub llm_endpoint: String,
    run_seq: AtomicU64,
}

impl OmpDiagnosisRunner {
    /// Build from the env ladder. `FACTORY_LLM_API_BASE` is REQUIRED: a
    /// diagnosis container without a model endpoint is a dead run, and a
    /// half-wired layer that fails every dispatch is worse than a loud
    /// start (the pr-agent precedent) — the caller degrades to watch-only
    /// on this error (announced once), it does not launch blind.
    ///
    /// Knobs: `FACTORY_TRACES_DIR` (traces + the `omp-state` scratch base
    /// derivation, the CLI's ladder), `FACTORY_FOREMAN_RUNNER_IMAGE`
    /// (default [`DEFAULT_RUNNER_IMAGE`]), `FACTORY_FOREMAN_DIAG_TIMEOUT_SECS`
    /// (default [`DEFAULT_DIAG_TIMEOUT_SECS`]), `FACTORY_PROMPTS_DIR` (the
    /// role-prompt ladder, the CLI's shape).
    pub fn from_env() -> Result<Self, crate::watcher::ForemanError> {
        let llm_endpoint =
            llm_host_port(&std::env::var("FACTORY_LLM_API_BASE").unwrap_or_default()).ok_or_else(
                || {
                    crate::watcher::ForemanError::Diagnosis(
                        "FACTORY_LLM_API_BASE is unset or empty: diagnosis needs the runtime model endpoint".to_string(),
                    )
                },
            )?;
        let traces_dir = env_path(
            "FACTORY_TRACES_DIR",
            &["/var/lib/factory/traces", "factory-traces"],
            "factory-traces",
        );
        // Sibling launches resolve bind sources on the HOST: a relative
        // traces dir would reach docker as a volume name, so pin it
        // absolute here (the CLI's cmd_run discipline).
        let traces_dir = match std::path::absolute(&traces_dir) {
            Ok(p) => p,
            Err(e) => {
                return Err(crate::watcher::ForemanError::Diagnosis(format!(
                    "traces dir {}: {e}",
                    traces_dir.display()
                )))
            }
        };
        let runner_image = nonempty_env("FACTORY_FOREMAN_RUNNER_IMAGE")
            .unwrap_or_else(|| DEFAULT_RUNNER_IMAGE.to_string());
        let timeout_secs = std::env::var("FACTORY_FOREMAN_DIAG_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_DIAG_TIMEOUT_SECS);
        let prompts_dir = env_path(
            "FACTORY_PROMPTS_DIR",
            &["/opt/factory/prompts", "prompts"],
            "/opt/factory/prompts",
        );
        Ok(Self {
            traces_dir,
            runner_image,
            timeout_secs,
            prompts_dir,
            llm_endpoint,
            run_seq: AtomicU64::new(0),
        })
    }

    /// One diagnosis run: role spec + context prompt → staged scratch →
    /// gated spec → container → redacted trace → verdict. Every failure
    /// path is a [`DiagnosisFailure`] (the tick records it as a failed
    /// diagnosis and moves on); the trace is written before any
    /// interpretation, so a parse failure still carries its trace.
    pub fn launch(&self, ctx: &DiagnosisContext) -> Result<DiagnosisOutcome, DiagnosisFailure> {
        let seq = self.run_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let run_id = format!("factory-foreman-diag-{seq}");
        // The role spec IS the verdict contract (prompts/foreman.md):
        // missing = failed diagnosis, loud.
        let role_path = self.prompts_dir.join("foreman.md");
        let role = std::fs::read_to_string(&role_path).map_err(|e| {
            DiagnosisFailure::new(format!("role prompt {}: {e}", role_path.display()))
        })?;
        let prompt = format!("{role}\n\n## Episode context\n\n{}", ctx.prompt);

        // Per-run omp staging (issue #38 discipline): a scratch dir mounted
        // rw at /agent with owner-mode copies of the omp config — never a
        // bind of the 600 host originals a cap-dropped root cannot read.
        let base = omp_state_base(&self.traces_dir);
        let scratch = stage_omp_scratch(&run_id, &base)?;

        let spec = diagnosis_spec(
            &self.runner_image,
            &self.llm_endpoint,
            self.timeout_secs,
            &scratch,
            &prompt,
            &run_id,
        );
        // The gate runs BEFORE the launch is even attempted (the sandbox
        // re-gates at run; the foreman judges first so a violation is a
        // recorded diagnosis failure, not a docker error).
        let violations = factory_exec::spec_violations(&spec);
        if !violations.is_empty() {
            return Err(DiagnosisFailure::new(format!(
                "launch rejected: {violations:?}"
            )));
        }
        let started = Instant::now();
        let exec = DockerSandbox::run(&spec, None)
            .map_err(|e| DiagnosisFailure::new(format!("docker: {e}")))?;
        // Redact→write BEFORE interpretation (11A §6): raw bytes never
        // reach disk. A trace that cannot be written fails the run — the
        // trace is a mandated artifact (the OmpAdapter discipline).
        let trace_path =
            write_redacted_trace(&self.traces_dir, &run_id, &exec.stdout, &exec.stderr)
                .map_err(|e| DiagnosisFailure::new(format!("trace: {e}")))?;
        let usage = to_budget_usage(
            &factory_agent::extract_run_usage(&exec.stdout),
            started.elapsed(),
        );
        if exec.exit_code != 0 {
            return Err(DiagnosisFailure {
                error: format!("exit {}: {}", exec.exit_code, failure_tail(&exec)),
                trace_path: Some(trace_path),
            });
        }
        let final_text =
            factory_agent::parse_run_output(&exec.stdout, &exec.stderr).map_err(|e| {
                DiagnosisFailure {
                    error: format!("{e}"),
                    trace_path: Some(trace_path.clone()),
                }
            })?;
        let parsed = verdict::parse_foreman(&final_text).map_err(|e| DiagnosisFailure {
            error: format!("{e}"),
            trace_path: Some(trace_path.clone()),
        })?;
        Ok(DiagnosisOutcome {
            verdict: parsed,
            usage,
            trace_path: Some(trace_path),
        })
    }
}

impl DiagnosisRunner for OmpDiagnosisRunner {
    fn diagnose(&self, ctx: &DiagnosisContext) -> Result<DiagnosisOutcome, DiagnosisFailure> {
        self.launch(ctx)
    }
}

/// The `omp-state` scratch base: `FACTORY_OMP_STATE_DIR` when set and
/// non-empty, else the traces dir's parent + `omp-state` (the CLI's
/// derivation). Shared by the diagnosis and Q&A runners — both stage
/// per-run scratch the same way (issue #38 discipline).
pub(crate) fn omp_state_base(traces_dir: &Path) -> PathBuf {
    match std::env::var("FACTORY_OMP_STATE_DIR") {
        Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
        _ => traces_dir.parent().unwrap_or(traces_dir).join("omp-state"),
    }
}

/// Stage one run's scratch: the omp config files as owner-mode 0600
/// copies (config/models missing = failed launch, loud — the flow's
/// staging rule), the Trilium-only mcp.json slice best-effort (the
/// daemon's rule: missing = no Trilium tools, the launch proceeds),
/// and the empty read-only `/work` dir (the spec's worktree stand-in:
/// docker always binds /work; a foreman container gets NO repo).
/// Shared by the diagnosis and Q&A runners.
pub(crate) fn stage_omp_scratch(run_id: &str, base: &Path) -> Result<PathBuf, DiagnosisFailure> {
    let scratch = base.join(run_id);
    std::fs::create_dir_all(&scratch)
        .map_err(|e| DiagnosisFailure::new(format!("scratch {}: {e}", scratch.display())))?;
    let config_src = nonempty_env("FACTORY_OMP_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/factory/.omp/agent/config.yml"));
    let models_src = nonempty_env("FACTORY_OMP_MODELS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/factory/.omp/agent/models.yml"));
    stage_owner_file(&config_src, &scratch, "config.yml")?;
    stage_owner_file(&models_src, &scratch, "models.yml")?;
    write_trilium_mcp_config(&scratch);
    let work = scratch.join("work");
    std::fs::create_dir_all(&work)
        .map_err(|e| DiagnosisFailure::new(format!("work dir {}: {e}", work.display())))?;
    Ok(scratch)
}

/// Write `traces_dir/<run_id>.trace.txt` (creating the directory):
/// the omp session header (when the stream carried one) + stdout +
/// stderr under a separator, the WHOLE body through
/// [`factory_store::redact`] before the bytes hit disk. Shared by the
/// diagnosis and Q&A runners.
///
/// Redaction inventory (documented): the Trilium MCP token — the ONE
/// credential that can ride a foreman container (the staged mcp.json
/// slice; the host file per `FACTORY_MCP_JSON`, the same convention
/// factory-agent's loader reads). The container's env is
/// [`factory_agent::DEFAULT_ENV`] only (no credential-shaped name
/// passes `spec_violations`), and the process env never crosses into
/// the container, so no other secret source exists to scrub.
pub(crate) fn write_redacted_trace(
    traces_dir: &Path,
    run_id: &str,
    stdout: &str,
    stderr: &str,
) -> Result<String, std::io::Error> {
    std::fs::create_dir_all(traces_dir)?;
    let path = traces_dir.join(format!("{run_id}.trace.txt"));
    let header = omp_session_id(stdout)
        .map(|id| format!("# omp session {id}\n"))
        .unwrap_or_default();
    let redactions: Vec<(String, String)> = load_trilium_token()
        .map(|token| vec![("trilium_token".to_string(), token)])
        .unwrap_or_default();
    let pairs: Vec<(&str, &str)> = redactions
        .iter()
        .map(|(n, v)| (n.as_str(), v.as_str()))
        .collect();
    let body = factory_store::redact(
        &format!("{header}{stdout}\n--- stderr ---\n{stderr}"),
        &pairs,
    );
    std::fs::write(&path, body)?;
    Ok(path.to_string_lossy().into_owned())
}

/// The foreman-pinned diagnosis [`TaskSpec`] (15A §8) — pure assembly,
/// docker never touched, so the shape is testable without a launch:
///
/// - `worktree` = the staged scratch's empty `work/` dir, READ-ONLY:
///   docker always binds a worktree at `/work`, and a diagnosis
///   container gets no repo content — an empty ro dir stands in (the
///   spec's "no worktree" made concrete);
/// - the only mount is the staged scratch at `/agent` (rw — omp writes
///   `agent.db` there); no repo-store mount, no token file, no cache;
/// - `network` = `GithubOnly` (the task network + baseline github
///   egress); `egress` carries EXACTLY ONE `runtime_llm` destination
///   (`host[:port]` from `FACTORY_LLM_API_BASE` — the baseline is
///   implicit, never listed);
/// - env = [`factory_agent::DEFAULT_ENV`] merged (PATH/HOME/
///   `PI_CODING_AGENT_DIR`), the allowlist derived name-only from the
///   assignments, `allow_credential_env: false`;
/// - `command` = [`factory_agent::omp_argv`] with `--max-time` capped at
///   the per-run budget;
/// - `container_name` = `factory-foreman-diag-<n>` (task_id 0: the
///   `factory-task<id>-` convention does not match, which is correct —
///   no task owns a diagnosis).
pub fn diagnosis_spec(
    runner_image: &str,
    llm_endpoint: &str,
    timeout_secs: u64,
    scratch: &Path,
    prompt: &str,
    run_id: &str,
) -> TaskSpec {
    let env_assignments = factory_agent::merge_env_assignments(&[]);
    let env_allowlist: Vec<String> = env_assignments.iter().map(|(k, _)| k.clone()).collect();
    TaskSpec {
        task_id: 0,
        runner_image: runner_image.to_string(),
        worktree: scratch.join("work"),
        network: NetworkPolicy::GithubOnly,
        env_allowlist,
        mounts: vec![Mount {
            host: scratch.to_path_buf(),
            container: "/agent".into(),
            read_only: false,
            repo_store: false,
            skills: false,
        }],
        cache_volumes: vec![],
        container_name: run_id.to_string(),
        worktree_readonly: true,
        command: factory_agent::omp_argv(prompt, timeout_secs, None, None),
        env_assignments,
        // No credential rides env or a file mount: the diagnosis carries
        // no GitHub credential at all (15A §8: no token by default).
        allow_credential_env: false,
        egress: vec![EgressDest {
            destination: llm_endpoint.to_string(),
            source: EgressSource::RuntimeLlm,
        }],
    }
}

/// Build the episode-context export for one candidate: the observation
/// rows for the signature plus per-task state, event log (oldest-first,
/// [`EVENT_LOG_BOUND`], event ids are the citation handles), latest
/// escalation, and run/usage rows — all bounded (module docs). Store
/// reads only; the result feeds [`DiagnosisContext::prompt`].
pub fn build_diagnosis_context(
    store: &Store,
    episode_id: u64,
    cluster_key: &str,
    signature: &str,
    task_ids: &[u64],
    observations: &[ForemanObservation],
) -> Result<DiagnosisContext, StoreError> {
    let rows = store.all_tasks()?;
    let mut out = format!(
        "# Foreman diagnosis — episode {episode_id}\n\n\
         provisional cluster key: {cluster_key}\n\
         failure signature: {signature}\n\
         tasks: {}\n",
        task_ids
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );

    out.push_str(&format!("\n## observations (signature {signature})\n"));
    let obs: Vec<&ForemanObservation> = observations
        .iter()
        .filter(|o| o.signature == signature)
        .collect();
    if obs.is_empty() {
        out.push_str("(none)\n");
    }
    for o in obs {
        out.push_str(&format!(
            "- #{} [{}] task {} @ {}: {}\n",
            o.id,
            o.trigger,
            o.task_id.map_or_else(|| "-".to_string(), |t| t.to_string()),
            o.at,
            crate::watcher::trunc_chars(&o.detail, OBSERVATION_DETAIL_CAP)
        ));
    }

    // Per-task sections, whole-section dropped past the context bound.
    let mut dropped = 0;
    for &id in task_ids {
        let section = task_section(store, id, rows.iter().find(|r| r.id == id))?;
        if out.chars().count() + section.chars().count() > CONTEXT_CHAR_CAP {
            dropped += 1;
            continue;
        }
        out.push_str(&section);
    }
    if dropped > 0 {
        out.push_str(&format!(
            "… {dropped} task section(s) omitted (context bound {CONTEXT_CHAR_CAP} chars)\n"
        ));
    }

    Ok(DiagnosisContext {
        episode_id,
        cluster_key: cluster_key.to_string(),
        signature: signature.to_string(),
        task_ids: task_ids.to_vec(),
        prompt: out,
    })
}

/// One task's section: state, event log (oldest-first, bounded, each
/// line char-capped), the latest escalation pair, and the run/usage rows.
pub(crate) fn task_section(
    store: &Store,
    id: u64,
    row: Option<&factory_store::TaskRow>,
) -> Result<String, StoreError> {
    let task = store.project(id)?;
    let events = store.replay(id)?;
    let repo = row.map(|r| r.repo.as_str()).unwrap_or("?");
    let mut s = format!("\n## task {id} (repo {repo}, state {:?})\n", task.state);
    s.push_str(&format!(
        "### event log (event #<seq> is the citation handle; oldest first, bound {EVENT_LOG_BOUND})\n"
    ));
    let omitted = events.len().saturating_sub(EVENT_LOG_BOUND);
    for rec in events.iter().take(EVENT_LOG_BOUND) {
        let line = serde_json::to_string(&rec.event)
            .unwrap_or_else(|_| "<unserializable event>".to_string());
        s.push_str(&format!(
            "#{} {} {}\n",
            rec.seq,
            rec.at.to_rfc3339(),
            crate::watcher::trunc_chars(&line, EVENT_LINE_CAP)
        ));
    }
    if omitted > 0 {
        s.push_str(&format!(
            "… {omitted} newer event(s) omitted (bound {EVENT_LOG_BOUND}/task)\n"
        ));
    }
    // The newest escalation pair: the worker writes one at every park.
    if let Some((reason, summary)) = store.escalations_for(id)?.pop() {
        s.push_str(&format!(
            "### latest escalation\n- {reason}: {}\n",
            crate::watcher::trunc_chars(&summary, ESCALATION_SUMMARY_CAP)
        ));
    }
    let runs = store.runs_for(id)?;
    if !runs.is_empty() {
        s.push_str("### runs\n");
        for r in &runs {
            let detail = r
                .detail
                .as_deref()
                .map(|d| {
                    format!(
                        " detail: {}",
                        crate::watcher::trunc_chars(d, RUN_DETAIL_CAP)
                    )
                })
                .unwrap_or_default();
            s.push_str(&format!(
                "- run {} attempt {} role {} status {} tokens {} tool_calls {} {}..{}{detail}\n",
                r.run_id,
                r.attempt,
                r.role,
                r.status,
                r.tokens.map_or_else(|| "?".to_string(), |t| t.to_string()),
                r.tool_calls
                    .map_or_else(|| "?".to_string(), |t| t.to_string()),
                r.started_at,
                r.finished_at.as_deref().unwrap_or("…"),
            ));
        }
    }
    if s.chars().count() > TASK_SECTION_CAP {
        s = crate::watcher::trunc_chars(&s, TASK_SECTION_CAP);
        s.push_str("\n… [task section truncated]\n");
    }
    Ok(s)
}

/// `host[:port]` from an OpenAI-completions base URL (11A §2): the
/// scheme and everything from the first path segment down are stripped —
/// `http://192.168.0.7:8088/v1` declares exactly `192.168.0.7:8088`.
/// Empty/unusable stays `None` (the caller fails loud, never opens a
/// hole — the pr-agent `llm_host_port` rule).
pub(crate) fn llm_host_port(api_base: &str) -> Option<String> {
    let base = api_base.trim();
    if base.is_empty() {
        return None;
    }
    let rest = match base.find("://") {
        Some(i) => &base[i + 3..],
        None => base,
    };
    let host = rest
        .split(['/', '?'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    (!host.is_empty()).then_some(host)
}

/// The env knob → path ladder (the CLI's `pick` shape): env var, else the
/// first EXISTING candidate, else the default.
pub(crate) fn env_path(var: &str, candidates: &[&str], default: &str) -> PathBuf {
    if let Ok(v) = std::env::var(var) {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    for c in candidates {
        let p = PathBuf::from(c);
        if p.exists() {
            return p;
        }
    }
    PathBuf::from(default)
}

pub(crate) fn nonempty_env(var: &str) -> Option<String> {
    std::env::var(var)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Stage one omp config file into the scratch as an owner-mode 0600 copy
/// (issue #38): the container runs as a cap-dropped root and cannot read
/// the 600 host original; the staged copy it reads as FILE OWNER carries
/// the same confidentiality. A missing/unreadable source FAILS the launch
/// here (the docker-fabricated-directory failure mode is worse).
fn stage_owner_file(src: &Path, scratch: &Path, name: &str) -> Result<(), DiagnosisFailure> {
    use std::os::unix::fs::PermissionsExt;
    let bytes = std::fs::read(src).map_err(|e| {
        DiagnosisFailure::new(format!(
            "staging omp config {name} from {}: {e}",
            src.display()
        ))
    })?;
    let dst = scratch.join(name);
    std::fs::write(&dst, bytes)
        .map_err(|e| DiagnosisFailure::new(format!("staging {name}: {e}")))?;
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| DiagnosisFailure::new(format!("mode {name}: {e}")))?;
    Ok(())
}

/// The Trilium-only slice of a host `mcp.json`: just the
/// `mcpServers.trilium` entry (the host file also carries the GitHub
/// PAT — only the trilium entry crosses into diagnosis containers, the
/// flow's rule). `None` on any parse/miss shape: Trilium tools are
/// additive, never a launch requirement.
fn trilium_only_mcp_json(host_text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(host_text).ok()?;
    let server = value.get("mcpServers")?.get("trilium")?.clone();
    serde_json::to_string_pretty(&serde_json::json!({ "mcpServers": { "trilium": server } })).ok()
}

/// Stage the Trilium-only MCP config into the scratch as `mcp.json`
/// (owner-mode 0600); best-effort: a missing/unreadable host file means
/// no Trilium tools in-container and the launch proceeds (the daemon's
/// staging rule).
fn write_trilium_mcp_config(scratch: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let host = nonempty_env("FACTORY_MCP_JSON")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/factory/.omp/agent/mcp.json"));
    let Ok(text) = std::fs::read_to_string(&host) else {
        return;
    };
    if let Some(json) = trilium_only_mcp_json(&text) {
        let dst = scratch.join("mcp.json");
        if std::fs::write(&dst, json).is_ok() {
            let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600));
        }
    }
}

/// The Trilium server `Authorization` value from the host `mcp.json`
/// text — the credential the runner stages (trilium-only slice) and the
/// trace redactor scrubs. Same convention as factory-agent's loader
/// (private there; the discipline is replicated, not imported).
fn trilium_token_from_mcp_json(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    value
        .get("mcpServers")?
        .get("trilium")?
        .get("headers")?
        .get("Authorization")?
        .as_str()
        .map(str::to_string)
}

fn load_trilium_token() -> Option<String> {
    let path = nonempty_env("FACTORY_MCP_JSON")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/factory/.omp/agent/mcp.json"));
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| trilium_token_from_mcp_json(&text))
}

/// The `{"type":"session"}` event's `id`, if present — trace header
/// metadata (the factory-agent scan, replicated: the helper is private
/// there).
fn omp_session_id(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["type"] == "session")
        .and_then(|event| event["id"].as_str().map(str::to_owned))
}

/// Last non-empty lines of a finished run, stderr first, for error
/// triage (the pr_agent `failure_tail` shape).
pub(crate) fn failure_tail(exec: &factory_exec::ExecResult) -> String {
    let lines: Vec<&str> = exec
        .stderr
        .lines()
        .chain(exec.stdout.lines())
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(8)
        .collect();
    if lines.is_empty() {
        return "<no output>".to_string();
    }
    lines.into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// The run's accounting as the full [`Usage`] shape `foreman_diagnoses`
/// stores: tokens + tool calls scraped from the omp stream, wall clock
/// measured, one invocation; the task-budget dimensions (ci reruns, PR
/// updates, review rounds, dollars) stay zero — a diagnosis spends no
/// task budget.
pub(crate) fn to_budget_usage(run: &factory_agent::RunUsage, wall: std::time::Duration) -> Usage {
    Usage {
        tokens: run.tokens,
        wall_clock_secs: wall.as_secs(),
        run_wall_clock_secs: wall.as_secs(),
        agent_invocations: 1,
        tool_calls: run.tool_calls,
        ci_reruns: 0,
        pr_updates: 0,
        review_rounds: 0,
        dollars_cents: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unique temp dir (the watcher test's TempDb idiom, dir-shaped).
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "factory-foreman-{tag}-{}-{nanos}-{}.d",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            TempDir(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn diagnosis_spec_is_the_pinned_foreman_shape() {
        // Pure builder test: NO docker launch. The shape is 15A §8.
        let scratch = Path::new("/srv/omp-state/factory-foreman-diag-1");
        let spec = diagnosis_spec(
            DEFAULT_RUNNER_IMAGE,
            "192.168.0.7:8088",
            DEFAULT_DIAG_TIMEOUT_SECS,
            scratch,
            "the prompt",
            "factory-foreman-diag-1",
        );
        // No repo: the worktree is the scratch's EMPTY work dir, ro.
        assert_eq!(spec.worktree, scratch.join("work"));
        assert!(spec.worktree_readonly);
        // The only mount is the staged scratch at /agent (rw): no
        // repo-store mount, no token file, no cache volume.
        assert_eq!(spec.mounts.len(), 1);
        assert_eq!(spec.mounts[0].container, Path::new("/agent"));
        assert!(!spec.mounts[0].read_only);
        assert!(!spec.mounts[0].repo_store);
        assert!(spec.cache_volumes.is_empty());
        // github-only network; egress = exactly ONE runtime_llm dest
        // (the github baseline is implicit, never listed).
        assert_eq!(spec.network, NetworkPolicy::GithubOnly);
        assert_eq!(spec.egress.len(), 1);
        assert_eq!(spec.egress[0].destination, "192.168.0.7:8088");
        assert_eq!(spec.egress[0].source, EgressSource::RuntimeLlm);
        // Env scrubbed to the standing allowlist shape: DEFAULT_ENV only,
        // allowlist derived name-only, no credential env.
        assert!(!spec.allow_credential_env);
        assert_eq!(spec.env_assignments.len(), factory_agent::DEFAULT_ENV.len());
        for (name, value) in &spec.env_assignments {
            assert!(spec.env_allowlist.contains(name), "{name}");
            assert!(factory_agent::DEFAULT_ENV
                .iter()
                .any(|(n, v)| n == name && v == value));
        }
        // omp argv, same shape as omp_argv with --max-time capped.
        assert_eq!(
            spec.command,
            factory_agent::omp_argv("the prompt", DEFAULT_DIAG_TIMEOUT_SECS, None, None)
        );
        assert!(spec.command.iter().any(|a| a == "--max-time"));
        assert!(spec
            .command
            .contains(&DEFAULT_DIAG_TIMEOUT_SECS.to_string()));
        // The launch gate judges it clean.
        assert!(
            factory_exec::spec_violations(&spec).is_empty(),
            "{:?}",
            factory_exec::spec_violations(&spec)
        );
        // Container naming + task id 0 (no task owns a diagnosis).
        assert_eq!(spec.container_name, "factory-foreman-diag-1");
        assert_eq!(spec.task_id, 0);
    }

    #[test]
    fn staging_writes_owner_only_copies_and_the_trilium_slice() {
        let dir = TempDir::new("staging");
        let scratch = dir.0.join("scratch");
        std::fs::create_dir_all(&scratch).expect("scratch");
        // A fake host omp config: staged byte-identical, owner-only.
        let src = dir.0.join("config.yml");
        std::fs::write(&src, b"provider: local\n").expect("src");
        stage_owner_file(&src, &scratch, "config.yml").expect("stage");
        let staged = std::fs::read(scratch.join("config.yml")).expect("read");
        assert_eq!(staged, b"provider: local\n");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(scratch.join("config.yml"))
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "staged config must be owner-only");
        // A missing source fails the launch HERE (loud, not a docker
        // fabricated directory later).
        assert!(stage_owner_file(&dir.0.join("nope.yml"), &scratch, "nope.yml").is_err());

        // A fake mcp.json carrying a GitHub PAT AND the trilium token:
        // only the trilium entry may cross.
        let mcp = r#"{"mcpServers":{"trilium":{"headers":{"Authorization":"Bearer tr1l1um-t0ken"}},"github":{"headers":{"Authorization":"Bearer gh_pat_secret"}}}}"#;
        let slice = trilium_only_mcp_json(mcp).expect("slice");
        let parsed: Value = serde_json::from_str(&slice).expect("json");
        assert!(parsed["mcpServers"]["trilium"].is_object());
        assert!(
            parsed["mcpServers"].get("github").is_none(),
            "the GitHub PAT must not cross into the slice"
        );
        assert_eq!(
            trilium_token_from_mcp_json(mcp).as_deref(),
            Some("Bearer tr1l1um-t0ken")
        );
        assert!(trilium_only_mcp_json("not json").is_none());
    }

    #[test]
    fn llm_host_port_strips_scheme_and_path() {
        assert_eq!(
            llm_host_port("http://192.168.0.7:8088/v1").as_deref(),
            Some("192.168.0.7:8088")
        );
        assert_eq!(
            llm_host_port("192.168.0.7:8088").as_deref(),
            Some("192.168.0.7:8088")
        );
        assert_eq!(
            llm_host_port("https://llm.example/v1/chat").as_deref(),
            Some("llm.example")
        );
        assert_eq!(llm_host_port(""), None);
        assert_eq!(llm_host_port("   "), None);
    }

    #[test]
    fn session_id_and_usage_mapping() {
        let stdout = "{\"type\":\"session\",\"id\":\"sess-9\"}\n{\"type\":\"message_end\",\"usage\":{\"totalTokens\":123}}\n";
        assert_eq!(omp_session_id(stdout).as_deref(), Some("sess-9"));
        assert_eq!(omp_session_id("no session line"), None);
        let run = factory_agent::extract_run_usage(stdout);
        assert_eq!(run.tokens, 123);
        let usage = to_budget_usage(&run, std::time::Duration::from_secs(42));
        assert_eq!(usage.tokens, 123);
        assert_eq!(usage.wall_clock_secs, 42);
        assert_eq!(usage.agent_invocations, 1);
        assert_eq!(usage.ci_reruns, 0);
    }
}
