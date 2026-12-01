//! The deterministic spine — every step is an event through the durable
//! store first (abort on any illegal transition), side effects second.
//! Agents only propose; approval, scope, checks, push, and the PR belong to
//! this module.
//!
//! M2 split (docs/specs/12A): `run_task` is the interactive PLANNING half
//! (Q&A -> plan versions -> terminal approval), ending at Approved/Rejected/
//! Escalated; `drive_implementation` is the daemon's resumable post-approval
//! chain (worktree -> implementer -> checks -> drift -> push -> PR), a pure
//! function of durable state so any crash replays it from the store.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use factory_agent::{
    parse_implementer, parse_planner, ImplementerVerdict, OmpAdapter, OmpLaunch, RunStatus,
    RuntimeError,
};
use factory_core::budget::default_budgets;
use factory_core::event::{EscalationReason, FailureKind, InterruptReason, TaskEvent};
use factory_core::finding::{Finding, FindingClass};
use factory_core::plan::{hash_body, scope_drift};
use factory_core::repo::RepoConfig;
use factory_core::state::{TaskState, TransitionError};
use factory_core::tier::RiskTier;
use factory_exec::{CacheVolume, DockerSandbox, ExecError, Mount, NetworkPolicy, TaskSpec};
use factory_github::{pr_body, GitHub, PrHead};
use factory_store::{PlanRow, RunStatusName, Store, StoreError};

/// Hard loop cap for the planner Q&A + plan-change cycle (v0 §8): the 4th
/// round asks a human, not the model, to resolve it.
pub const MAX_PLAN_CYCLES: u64 = 3;
/// Wall-time cap handed to `omp --max-time` per agent run.
pub const AGENT_TIMEOUT_SECS: u64 = 1800;
/// How much failing-check stderr a fixer batch sees.
pub const CHECK_TAIL_BYTES: usize = 8 * 1024;

/// Everything the flow touches that isn't the repo config: the durable
/// store (its genesis `TaskCreated` carries the prompt; `task_id` selects
/// the row every event and side effect belongs to), the agent adapter, the
/// GitHub client, the ssh identity for daemon-side pushes, and the two host
/// directories (role prompts, run traces).
pub struct Deps {
    pub store: Store,
    pub task_id: u64,
    pub omp: OmpAdapter,
    pub gh: GitHub,
    pub ssh_key: PathBuf,
    pub known_hosts: PathBuf,
    pub prompts_dir: PathBuf,
    pub traces_dir: PathBuf,
}

/// Where the daemon's resumable implementation chain parked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// Chain complete: pushed, PR adopted-or-created, `PrCreated` recorded.
    PrCreated,
    /// Scope drift detected: `ScopeDriftDetected` + `PlanGenerated(v+1)`
    /// recorded; a human `factory approve` unblocks the next drive.
    AwaitingPlanApproval,
    /// Second red checks or a spent budget: `Escalated`/`BudgetExhausted`
    /// recorded with its summary row (docs/specs/12A §10).
    Escalated,
    /// M3 watch drive (docs/specs/8A, contract §7): nothing completed — CI
    /// pending, round open, or the head simply re-polled. Replay-idempotent;
    /// the next tick continues where this one stopped.
    Waiting,
    /// The merge observer saw the PR merged (12A `Merged` row): the task
    /// reached its terminal `Merged` state.
    Merged,
}

/// What a finished planning half produced. The M2 planning run never opens
/// a PR (`pr` is `None`, `pr_url` empty) — implementation is the daemon's
/// resumable chain; `state` is the projected log state, so the caller's
/// exit code is derived, never narrated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    pub pr: Option<PrHead>,
    pub state: TaskState,
    pub plan_hash: String,
    pub pr_url: String,
}

#[derive(Debug, thiserror::Error)]
pub enum FlowError {
    #[error("event store: {0}")]
    Store(#[from] StoreError),
    #[error("illegal transition: {0}")]
    Transition(#[from] TransitionError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("git: {0}")]
    Git(#[from] factory_git::GitError),
    #[error("container: {0}")]
    Exec(#[from] ExecError),
    #[error("agent runtime: {0}")]
    Agent(#[from] RuntimeError),
    /// A named implementer run ended inside the drive and its run row is
    /// already closed (`failed`: non-zero exit/bad verdict -> `Failed`;
    /// otherwise -> `Interrupted`). The worker maps this to
    /// `AgentRunFailed`/`AgentRunInterrupted` (docs/specs/12A §5).
    #[error("implementer run {run_id} {}", if *failed { "failed" } else { "was interrupted" })]
    AgentRun { run_id: String, failed: bool },
    #[error("github: {0}")]
    Github(#[from] factory_github::GhError),
    #[error("unusable plan verdict: {0}")]
    Plan(String),
    #[error("json codec: {0}")]
    Json(#[from] serde_json::Error),
    #[error("stdin closed before the human decided")]
    Stdin,
}

/// The approval line vocabulary: one line, three decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    Approve,
    Reject,
    Changes(String),
}

/// Pure approval-line parse: `approve` / `reject` / `changes <notes>`;
/// anything else is `None` and re-prompts.
pub fn parse_approval(line: &str) -> Option<Approval> {
    let line = line.trim();
    if line.eq_ignore_ascii_case("approve") {
        Some(Approval::Approve)
    } else if line.eq_ignore_ascii_case("reject") {
        Some(Approval::Reject)
    } else if let Some(notes) = line.strip_prefix("changes ").or_else(|| {
        line.strip_prefix("Changes ")
            .or_else(|| line.strip_prefix("CHANGES "))
    }) {
        let notes = notes.trim();
        if notes.is_empty() {
            None
        } else {
            Some(Approval::Changes(notes.to_string()))
        }
    } else {
        None
    }
}

/// Read one line after printing nothing (the caller printed the question).
/// EOF is a hard error: a run whose human channel died must not silently
/// approve anything.
pub fn prompt_line(input: &mut impl BufRead, _out: &mut impl Write) -> Result<String, FlowError> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Err(FlowError::Stdin);
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// One answer per question, in order — the ask cycle's whole terminal half.
pub fn collect_answers(
    questions: &[String],
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<Vec<String>, FlowError> {
    let mut answers = Vec::with_capacity(questions.len());
    for (i, q) in questions.iter().enumerate() {
        writeln!(
            out,
            "planner question {}/{len}: {q}",
            i + 1,
            len = questions.len()
        )?;
        write!(out, "> ")?;
        out.flush()?;
        answers.push(prompt_line(input, out)?);
    }
    Ok(answers)
}

/// Read approval lines until one parses; unknown input re-prompts without
/// consuming a plan cycle.
pub fn approval_loop(
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<Approval, FlowError> {
    loop {
        writeln!(out, "approve | reject | changes <notes> ?")?;
        write!(out, "> ")?;
        out.flush()?;
        let line = prompt_line(input, out)?;
        match parse_approval(&line) {
            Some(a) => return Ok(a),
            None => writeln!(out, "unrecognized input: {line:?}")?,
        }
    }
}

/// Yes/no gate reused by the scope-drift confirmation.
pub fn confirm(
    input: &mut impl BufRead,
    out: &mut impl Write,
    question: &str,
) -> Result<bool, FlowError> {
    loop {
        writeln!(out, "{question} [y/n]")?;
        write!(out, "> ")?;
        out.flush()?;
        let line = prompt_line(input, out)?.to_ascii_lowercase();
        let line = line.trim().to_string();
        match line.as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            other => writeln!(out, "unrecognized input: {other:?}")?,
        }
    }
}

/// Planner tier string → `RiskTier`. Unknown strings are a failed launch,
/// not a default: silently downgrading a tier-3 plan to tier 2 would erase
/// the escalation policy the tier exists to enforce.
pub fn map_tier(tier: &str) -> Result<RiskTier, FlowError> {
    match tier.trim().to_ascii_lowercase().as_str() {
        "tier1" | "tier 1" => Ok(RiskTier::Tier1),
        "tier2" | "tier 2" => Ok(RiskTier::Tier2),
        "tier3" | "tier 3" => Ok(RiskTier::Tier3),
        other => Err(FlowError::Plan(format!(
            "planner tier {other:?} is not tier1|tier2|tier3"
        ))),
    }
}

/// The approval-bound plan body: deterministic markdown from the verdict
/// fields. Same input, same bytes, same hash — that property is what makes
/// the approval binding checkable.
pub fn assemble_plan_md(
    summary: &str,
    scope_paths: &[String],
    protected_path_decls: &[String],
    acceptance_criteria: &[String],
) -> String {
    let mut md = format!("# Plan\n\n{summary}\n\n## Scope\n\n");
    for p in scope_paths {
        md.push_str(&format!("- `{p}`\n"));
    }
    md.push_str("\n## Protected paths declared\n\n");
    if protected_path_decls.is_empty() {
        md.push_str("- none\n");
    } else {
        for p in protected_path_decls {
            md.push_str(&format!("- `{p}`\n"));
        }
    }
    md.push_str("\n## Acceptance criteria\n\n");
    for c in acceptance_criteria {
        md.push_str(&format!("- {c}\n"));
    }
    md
}

/// Same, extended after approved scope drift: the original body verbatim
/// (the human approved those words) plus the newly authorized paths.
pub fn extend_plan_md(body: &str, extra_scope: &[String]) -> String {
    let mut md = body.trim_end().to_string();
    md.push_str("\n\n## Scope extension (approved drift)\n\n");
    for p in extra_scope {
        md.push_str(&format!("- `{p}`\n"));
    }
    md
}

/// One finding as a fix-packet line: site, severity/class vocabulary, the
/// reviewer's rationale, and its suggested fix when the reviewer dared one
/// (contract §7: findings packets carry file:line, severity, class,
/// rationale, suggested_fix — questions never reach this prompt).
pub(crate) fn finding_line(f: &Finding) -> String {
    let sev = serde_json::to_string(&f.severity)
        .unwrap_or_default()
        .trim_matches('"')
        .to_string();
    let class = serde_json::to_string(&f.class)
        .unwrap_or_default()
        .trim_matches('"')
        .to_string();
    let mut line = format!(
        "- `{}:{}` [{sev}/{class}] (by {}): {}",
        f.file, f.line, f.reviewer, f.rationale
    );
    if let Some(fix) = &f.suggested_fix {
        line.push_str(&format!("\n  suggested fix: {fix}"));
    }
    line.push('\n');
    line
}

/// Check-round verdict: any red check gets exactly one fixer batch; a second
/// red round escalates instead of looping the model against CI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckDecision {
    Pass,
    Fix,
    Escalate,
}

pub fn decide_after_check_fail(failures: &[usize], fixer_used: bool) -> CheckDecision {
    match (failures.is_empty(), fixer_used) {
        (true, _) => CheckDecision::Pass,
        (false, false) => CheckDecision::Fix,
        (false, true) => CheckDecision::Escalate,
    }
}

/// Last `max` bytes of `s` on a char boundary (stderr is lossy-utf8 already,
/// but slicing at an arbitrary byte would still panic).
pub fn tail_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

pub(crate) fn env_or(name: &str, default: &str) -> PathBuf {
    std::env::var(name)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(default))
}

/// The recon-pinned container env for agent runs. PATH/HOME/
/// PI_CODING_AGENT_DIR ride in via `factory_agent::DEFAULT_ENV`; these two
/// are the flow's additions, both inside the registry allowlist.
/// `CARGO_TARGET_DIR=/tmp/omp-target` keeps `target/` out of the worktree so
/// `commit_all` can never stage build artifacts.
pub(crate) fn agent_env() -> Vec<(String, String)> {
    vec![
        ("CARGO_TARGET_DIR".into(), "/tmp/omp-target".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
    ]
}

/// Per-task scratch dir mounted rw at `/agent` (omp needs to write
/// `agent.db` there); the auth files land inside it as read-only files.
fn agent_scratch_dir(traces_dir: &Path, task_id: u64) -> Result<PathBuf, FlowError> {
    let dir = traces_dir
        .parent()
        .unwrap_or(traces_dir)
        .join("omp-state")
        .join(format!("task-{task_id}"));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub(crate) fn agent_mounts(traces_dir: &Path, task_id: u64) -> Result<Vec<Mount>, FlowError> {
    let scratch = agent_scratch_dir(traces_dir, task_id)?;
    Ok(vec![
        Mount {
            host: scratch,
            container: "/agent".into(),
            read_only: false,
            repo_store: false,
        },
        Mount {
            host: env_or("FACTORY_OMP_CONFIG", "/home/factory/.omp/agent/config.yml"),
            container: "/agent/config.yml".into(),
            read_only: true,
            repo_store: false,
        },
        Mount {
            host: env_or("FACTORY_OMP_MODELS", "/home/factory/.omp/agent/models.yml"),
            container: "/agent/models.yml".into(),
            read_only: true,
            repo_store: false,
        },
    ])
}

fn registry_cache(repo: &str) -> CacheVolume {
    CacheVolume {
        name: format!("factory-{repo}-cargo-registry"),
        container: "/usr/local/cargo/registry".into(),
    }
}

fn target_cache(repo: &str) -> CacheVolume {
    CacheVolume {
        name: format!("factory-{repo}-target"),
        container: "/tmp/omp-target".into(),
    }
}

/// The run's event recorder over the durable store: `m1:<task>:<step>:<event-name>`
/// keys for the interactive planning half, canonical deterministic keys
/// (`impl:{run_id}`, `worktree:{task}`, ...) for the resumable drive where a
/// step counter would restart on every tick; a rejected transition aborts
/// the flow (the event was not written). The task id inside the planning key
/// is load-bearing: `dedup_key` is globally UNIQUE, so a bare step counter
/// made the SECOND task's first event collide with the FIRST task's (live
/// task 2: its `PlanningStarted` deduped against task 1's and the plan append
/// died as Received-rejects-PlanGenerated).
struct Recorder {
    store: Store,
    task_id: u64,
    step: u32,
}

impl Recorder {
    fn new(store: Store, task_id: u64) -> Self {
        Recorder {
            store,
            task_id,
            step: 0,
        }
    }

    /// Planning-half append: the step counter is stable because the whole
    /// half runs in one interactive process.
    fn record(&mut self, name: &str, event: TaskEvent) -> Result<(), FlowError> {
        self.step += 1;
        let key = format!("m1:{}:{}:{name}", self.task_id, self.step);
        self.record_keyed(&key, event)?;
        Ok(())
    }

    /// Append under a canonical deterministic dedup key: a replayed drive
    /// step lands on the same key, so the second insert is ignored (12A §6).
    /// Returns whether THIS call appended.
    fn record_keyed(&self, key: &str, event: TaskEvent) -> Result<bool, FlowError> {
        match self.store.record(self.task_id, &event, key) {
            Ok(appended) => Ok(appended),
            Err(StoreError::Transition(t)) => Err(FlowError::Transition(t)),
            Err(e) => Err(FlowError::Store(e)),
        }
    }

    /// The stored projection (the same truth `factory status` prints).
    fn state(&self) -> Result<TaskState, FlowError> {
        Ok(self.store.project(self.task_id)?.state)
    }
}

/// Cancel-path hygiene: `--rm` already reaped finished containers, but every
/// early return names what it launched so `docker rm -f` is asked anyway;
/// already-gone is success in `remove`.
fn cleanup_containers(names: &[String]) {
    for name in names {
        let _ = DockerSandbox::remove(name);
    }
}

/// One planner run: repo checkout read-only at /work, GitHub egress, the
/// `/agent` scratch plus ro auth files, registry cache warm.
fn planner_launch(
    cfg: &RepoConfig,
    traces_dir: &Path,
    task_id: u64,
    seq: u64,
) -> Result<OmpLaunch, FlowError> {
    Ok(OmpLaunch {
        runner_image: cfg.runner_image.clone(),
        worktree: cfg.checkout.clone(),
        worktree_readonly: true,
        mounts: agent_mounts(traces_dir, task_id)?,
        env_assignments: agent_env(),
        cache_volumes: vec![registry_cache(&cfg.name)],
        network: NetworkPolicy::GithubOnly,
        container_name: format!("factory-task{task_id}-planner-{seq}"),
    })
}

fn implementer_launch(
    cfg: &RepoConfig,
    traces_dir: &Path,
    task_id: u64,
    worktree: &Path,
    seq: u32,
) -> Result<OmpLaunch, FlowError> {
    // The linked worktree's gitdir lives in the PRIMARY checkout
    // (`<checkout>/.git/worktrees/task-N`, reached via the absolute
    // path written in `/work/.git`). Without the checkout mounted at the
    // same absolute path, git in the container cannot resolve the
    // common dir and the agent invents a private store — live run 11:
    // commits stranded in a "reconstructed" repo with no origin refs.
    let mut mounts = agent_mounts(traces_dir, task_id)?;
    mounts.push(Mount {
        host: cfg.checkout.clone(),
        container: cfg.checkout.clone(),
        read_only: false,
        repo_store: true,
    });
    Ok(OmpLaunch {
        runner_image: cfg.runner_image.clone(),
        worktree: worktree.to_path_buf(),
        worktree_readonly: false,
        mounts,
        env_assignments: agent_env(),
        cache_volumes: vec![registry_cache(&cfg.name), target_cache(&cfg.name)],
        network: NetworkPolicy::GithubOnly,
        container_name: format!("factory-task{task_id}-implementer-{seq}"),
    })
}

pub(crate) fn check_spec(
    cfg: &RepoConfig,
    task_id: u64,
    worktree: &Path,
    index: usize,
    command: &str,
) -> TaskSpec {
    let mut env = agent_env();
    env.push((
        "PATH".into(),
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/cargo/bin".into(),
    ));
    env.push(("HOME".into(), "/tmp".into()));
    env.push(("PI_CODING_AGENT_DIR".into(), "/agent".into()));
    TaskSpec {
        task_id,
        runner_image: cfg.runner_image.clone(),
        worktree: worktree.to_path_buf(),
        network: NetworkPolicy::GithubOnly,
        env_allowlist: cfg.env_allowlist.clone(),
        mounts: Vec::new(),
        cache_volumes: vec![registry_cache(&cfg.name), target_cache(&cfg.name)],
        container_name: format!("factory-task{task_id}-check{index}"),
        worktree_readonly: false,
        // Non-login shell: `bash -lc` re-sources /etc/profile, which
        // resets PATH and hides /usr/local/cargo/bin from every check
        // (live run 9: all checks died with 127).
        command: vec!["bash".into(), "-c".into(), command.to_string()],
        env_assignments: env,
        allow_credential_env: false,
    }
}

/// Run every registered check; returns the indices that exited non-zero.
/// Every check always runs (a full red picture beats a fail-fast peek at the
/// cost of context — the fixer sees all of it in its batch prompt).
pub(crate) fn run_checks(
    cfg: &RepoConfig,
    task_id: u64,
    worktree: &Path,
    launched: &mut Vec<String>,
    out: &mut dyn Write,
) -> Result<Vec<(usize, String, String)>, FlowError> {
    let mut failed = Vec::new();
    for (i, cmd) in cfg.checks.iter().enumerate() {
        let spec = check_spec(cfg, task_id, worktree, i, cmd);
        launched.push(spec.container_name.clone());
        let exec = DockerSandbox::run(&spec, None)?;
        if exec.exit_code != 0 {
            writeln!(out, "check {i} FAILED (exit {}): {cmd}", exec.exit_code)?;
            failed.push((i, cmd.clone(), tail_str(&exec.stderr, CHECK_TAIL_BYTES)));
        } else {
            writeln!(out, "check {i} green: {cmd}")?;
        }
    }
    Ok(failed)
}

/// prompt in, approved plan out: the interactive PLANNING half. Plan Q&A ->
/// `plan_versions` rows -> terminal approval, ending at Approved (handoff to
/// the daemon), Rejected, or Escalated (loop cap). Terminal decisions
/// (answers, approval) read the process stdin; everything the human sees is
/// written to `out`. The post-approval chain lives in
/// [`drive_implementation`], resumable by the worker from the store.
pub fn run_task(
    cfg: &RepoConfig,
    prompt: &str,
    deps: &mut Deps,
    out: &mut impl Write,
) -> Result<RunOutcome, FlowError> {
    // Destructure once so the recorder's store clone never collides with
    // the adapter/client borrows the phases take independently.
    let Deps {
        store,
        task_id,
        omp,
        gh: _,
        ssh_key: _,
        known_hosts: _,
        prompts_dir,
        traces_dir,
    } = deps;
    let task_id = *task_id;
    let mut rec = Recorder::new(store.clone(), task_id);
    let mut launched: Vec<String> = Vec::new();
    let stdin = std::io::stdin();
    let mut input = stdin.lock();

    let outcome = match plan_and_approve(
        cfg,
        prompt,
        omp,
        store,
        prompts_dir,
        traces_dir,
        &mut rec,
        &mut input,
        out,
        &mut launched,
    )? {
        ApprovalPhase::Approved(plan) => RunOutcome {
            pr: None,
            state: rec.state()?,
            plan_hash: plan.hash,
            pr_url: String::new(),
        },
        ApprovalPhase::Finished(o) => o,
    };
    cleanup_containers(&launched);
    Ok(outcome)
}

/// The daemon's resumable post-approval chain — one pass over the whole
/// 6-step sequence, each step check-exists-before-create so a crash replays
/// it from the store and lands on the existing artifact (docs/specs/12A
/// §5, §7): fetch+worktree -> implementer attempt -> checks (one fixer
/// batch, second red escalates) -> commit/drift gate -> push ->
/// adopt-or-create PR. The approved plan and the task prompt are read from
/// storage (hash-bound), never from memory.
pub fn drive_implementation(
    cfg: &RepoConfig,
    deps: &mut Deps,
    out: &mut dyn Write,
) -> Result<StepOutcome, FlowError> {
    let Deps {
        store,
        task_id,
        omp,
        gh,
        ssh_key,
        known_hosts,
        prompts_dir,
        traces_dir,
    } = deps;
    let task_id = *task_id;
    let rec = Recorder::new(store.clone(), task_id);

    // The approved plan is the newest stored `plan_version` row: an
    // unapproved latest parks the task in `AwaitingPlanApproval`, so a
    // drive in flight can only mean the latest row is the approved one.
    let plan = store
        .latest_plan_version(task_id)?
        .ok_or_else(|| FlowError::Plan(format!("task {task_id}: no plan version stored")))?;
    let tier = plan_tier(&plan);
    let prompt = task_prompt(store, task_id)?;

    let mut launched: Vec<String> = Vec::new();

    // 1. fetch + worktree, idempotent: the `worktree:{task}` dedup key
    // suppresses the replayed append, the path check skips `git worktree
    // add` on the existing tree — the prior attempt's partial diff survives
    // in it for the agent to continue from (12A §5 step 5).
    factory_git::fetch_ssh(&cfg.checkout, &cfg.github.ssh_url(), ssh_key, known_hosts)?;
    let planned =
        factory_git::worktree_path(&cfg.worktrees_root.to_string_lossy(), &cfg.name, task_id);
    let worktree = if planned.exists() {
        planned
    } else {
        factory_git::create_worktree(
            &cfg.checkout,
            &cfg.worktrees_root,
            &cfg.name,
            task_id,
            &cfg.base_branch,
        )?
    };
    rec.record_keyed(
        &format!("worktree:{task_id}"),
        TaskEvent::WorktreeCreated {
            path: worktree.to_string_lossy().into_owned(),
        },
    )?;

    // M3 §7: fix batches. With an open PR whose head CI is red or whose
    // head carries open blocking findings, this attempt is a FIX BATCH: the
    // prompt grows a packet (failing checks + local re-run tails +
    // registered CI-repro tails + findings), and a CI batch spends one
    // `ci_reruns` budget unit before the gate below reads the updated
    // usage. HumanQuestion findings NEVER enter the packet (8A §2: those
    // belong to the human, not the model). Exactly ONE implementer run per
    // round — the existing second-red escalation below stays intact.
    let recorded_head = store.latest_head(task_id)?;
    let mut fix_packet = String::new();
    if let Some((_, head)) = &recorded_head {
        let rollup = store.ci_rollup(task_id, head, &cfg.required_checks)?;
        let open: Vec<_> = store
            .findings_for(task_id, head)?
            .into_iter()
            .filter(|f| f.class != FindingClass::HumanQuestion)
            .collect();
        let blocking = open.iter().filter(|f| f.blocks()).count();
        if !rollup.failed.is_empty() || blocking > 0 {
            fix_packet.push_str("\n\n## Fix batch — this head failed verification\n");
            if !rollup.failed.is_empty() {
                fix_packet.push_str(&format!("\n### GitHub CI red at `{head}`\n\n"));
                for fc in &rollup.failed {
                    fix_packet.push_str(&format!(
                        "- `{}` concluded `{}`{}\n",
                        fc.name,
                        fc.conclusion.as_deref().unwrap_or("unknown"),
                        fc.url
                            .as_deref()
                            .map(|u| format!(" — {u}"))
                            .unwrap_or_default(),
                    ));
                }
                // Local re-runs on the current tree: the same gates the
                // pre-PR pass runs, failing tails straight into the packet.
                for (i, cmd, tail) in run_checks(cfg, task_id, &worktree, &mut launched, out)? {
                    fix_packet.push_str(&format!(
                        "\n### Local re-run: check {i} `{cmd}`\n\n{tail}\n"
                    ));
                }
                // Registered Actions reproductions for the failed checks —
                // the CI-only gates, run in the same check containers.
                for (k, repro) in cfg.ci_repro.iter().enumerate() {
                    if !rollup.failed.iter().any(|f| f.name == repro.name) {
                        continue;
                    }
                    // Indexed past the local checks so container names
                    // (`factory-task<id>-check<idx>`) never collide.
                    let idx = cfg.checks.len() + k;
                    let spec = check_spec(cfg, task_id, &worktree, idx, &repro.command);
                    launched.push(spec.container_name.clone());
                    let exec = DockerSandbox::run(&spec, None)?;
                    if exec.exit_code != 0 {
                        writeln!(
                            out,
                            "task {task_id}: CI repro `{}` red (exit {})",
                            repro.name, exec.exit_code
                        )?;
                        fix_packet.push_str(&format!(
                            "\n### CI repro `{}` (`{}`) — red\n\n{}\n",
                            repro.name,
                            repro.command,
                            tail_str(&exec.stderr, CHECK_TAIL_BYTES),
                        ));
                    } else {
                        // Green here, red in Actions: the packet says so —
                        // the environment difference IS the diagnosis.
                        fix_packet.push_str(&format!(
                            "\n### CI repro `{}` (`{}`): green in this container\n",
                            repro.name, repro.command
                        ));
                    }
                }
                // The dispatch spends a CI re-run (12A §8 budget; the
                // budget gate in `run_implementer_attempt` sees it).
                store.add_ci_rerun(task_id)?;
            }
            if blocking > 0 {
                fix_packet.push_str("\n### Reviewer findings on the current head\n\n");
                for f in open.iter().filter(|f| f.blocks()) {
                    fix_packet.push_str(&finding_line(f));
                }
                let suggestions: Vec<&_> = open.iter().filter(|f| !f.blocks()).collect();
                if !suggestions.is_empty() {
                    fix_packet.push_str("\nOptional suggestions (resolve or justify):\n\n");
                    for f in suggestions {
                        fix_packet.push_str(&finding_line(f));
                    }
                }
            }
        }
    }

    // 2.-4. implementer attempt(s) behind the dispatch budget gate.
    let base_prompt = read_prompt_file(prompts_dir, "implementer.md")?;
    let impl_prompt = format!(
        "{base_prompt}\n\n## Approved plan (hash `{}`)\n\n{}\n\n## Task\n\n{}\n{fix_packet}",
        plan.hash, plan.body, prompt
    );
    let verdict = match run_implementer_attempt(
        store,
        &rec,
        omp,
        cfg,
        traces_dir,
        task_id,
        &worktree,
        &impl_prompt,
        tier,
        &mut launched,
    )? {
        AttemptOutcome::Escalated => {
            cleanup_containers(&launched);
            return Ok(StepOutcome::Escalated);
        }
        AttemptOutcome::Done { verdict } => verdict,
    };
    let evidence = format!(
        "{}\n\nrisk: {}\nhow to revert: {}",
        verdict
            .evidence
            .unwrap_or_else(|| "(no evidence reported)".into()),
        verdict.risk.unwrap_or_else(|| "unspecified".into()),
        verdict
            .how_to_revert
            .unwrap_or_else(|| "git revert the task commit".into()),
    );

    // Deterministic gate, one fixer batch on red, escalate on second red.
    let mut fixer_used = false;
    let mut failed = run_checks(cfg, task_id, &worktree, &mut launched, out)?;
    loop {
        match decide_after_check_fail(
            &failed.iter().map(|(i, ..)| *i).collect::<Vec<_>>(),
            fixer_used,
        ) {
            CheckDecision::Pass => break,
            CheckDecision::Fix => {
                fixer_used = true;
                let report = failed
                    .iter()
                    .map(|(i, cmd, tail)| format!("check {i} `{cmd}` failed:\n{tail}"))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let fix_prompt =
                    format!("{impl_prompt}\n\n## Check failures — fix exactly these\n\n{report}\n");
                match run_implementer_attempt(
                    store,
                    &rec,
                    omp,
                    cfg,
                    traces_dir,
                    task_id,
                    &worktree,
                    &fix_prompt,
                    tier,
                    &mut launched,
                )? {
                    AttemptOutcome::Escalated => {
                        cleanup_containers(&launched);
                        return Ok(StepOutcome::Escalated);
                    }
                    AttemptOutcome::Done { .. } => {}
                }
                failed = run_checks(cfg, task_id, &worktree, &mut launched, out)?;
            }
            CheckDecision::Escalate => {
                let seq = store.usage(task_id)?.agent_invocations;
                rec.record_keyed(
                    &format!("escalated:{task_id}:loop_cap:{seq}"),
                    TaskEvent::Escalated {
                        reason: EscalationReason::LoopCap,
                    },
                )?;
                for (i, cmd, tail) in &failed {
                    writeln!(out, "still red — check {i} `{cmd}`:\n{tail}")?;
                }
                let head = factory_git::head_sha(&worktree).unwrap_or_default();
                let failing = failed
                    .iter()
                    .map(|(i, cmd, _)| format!("check {i} `{cmd}` red at head `{head}`"))
                    .collect::<Vec<_>>();
                let events = store.replay(task_id)?;
                store.write_escalation(
                    task_id,
                    "loop_cap",
                    &crate::worker::escalation_summary(
                        EscalationReason::LoopCap,
                        &failing,
                        &events,
                    ),
                )?;
                cleanup_containers(&launched);
                return Ok(StepOutcome::Escalated);
            }
        }
    }

    // 5. Commit first: scope drift is a committed-tree question
    // (touched_paths diffs `origin/<base>...HEAD`), so the drift gate runs
    // post-commit and only the push waits on it.
    let first_summary_line = approved_first_summary_line(&plan.body);
    factory_git::commit_all(
        &worktree,
        &format!("factory(task-{task_id}): impl — {first_summary_line}"),
    )?;
    let touched = factory_git::touched_paths(&worktree, &cfg.base_branch)?;
    let drift = scope_drift(&plan.scope_paths, &touched);
    if !drift.is_empty() {
        // Content-addressed dedup key: a crash replay that rediscovers the
        // same drift appends nothing twice (12A §6).
        rec.record_keyed(
            &format!("drift:{task_id}:{}", hash_body(&drift.join("\n"))),
            TaskEvent::ScopeDriftDetected {
                paths: drift.clone(),
            },
        )?;
        writeln!(out, "scope drift — touched outside the approved plan:")?;
        for p in &drift {
            writeln!(out, "  {p}")?;
        }
        let body = extend_plan_md(&plan.body, &drift);
        let hash = hash_body(&body);
        let scope = plan
            .scope_paths
            .iter()
            .chain(drift.iter())
            .cloned()
            .collect::<Vec<_>>();
        let acceptance = parse_acceptance_criteria(&body);
        // check-exists-before-create: a crash between the insert and the
        // `PlanGenerated` append must not mint a second extended row.
        let version = match store.latest_unapproved_plan(task_id)? {
            Some(pending) if pending.hash == hash => pending.id,
            _ => store.insert_plan_version(task_id, &hash, &body, tier, &scope, &acceptance)?,
        };
        rec.record_keyed(
            &format!("plan_generated:{task_id}:{version}"),
            TaskEvent::PlanGenerated {
                plan_version_id: version,
                hash,
                tier,
            },
        )?;
        writeln!(
            out,
            "task {task_id}: extended plan v{version} awaiting `factory approve` — daemon continues on approval"
        )?;
        cleanup_containers(&launched);
        return Ok(StepOutcome::AwaitingPlanApproval);
    }

    // 6. Daemon-side push with the deploy key (mechanical master-guard
    // inside factory-git), then the PR. Idempotence: check GitHub for an
    // open PR from the task branch FIRST and adopt it — a crash between
    // push and `PrCreated` must never open a second PR (12A §5 step 6).
    // `PrCreated` records the sha as GitHub saw it, not what local claims.
    let branch = factory_git::branch_name(task_id);
    factory_git::push_branch(
        &worktree,
        &cfg.github.ssh_url(),
        ssh_key,
        known_hosts,
        &branch,
    )?;
    let title = format!("factory(task-{task_id}): {first_summary_line}");
    // M3 §7: when the task ALREADY has a recorded head, this push is a
    // fix-batch re-push, not a creation: `PrUpdated { sha }` (which re-enters
    // the watch loop via its `apply` arm) replaces the `PrCreated` append —
    // `PrCreated` stays first-push-only. A same-sha re-push (crash between
    // push and append) falls through to the adopt-and-record path so the
    // replayed append still lands under its canonical key.
    let pushed_sha = factory_git::head_sha(&worktree)?;
    if let Some((pr_number, recorded)) = &recorded_head {
        if recorded != &pushed_sha {
            rec.record_keyed(
                &format!("m3:prupd:{task_id}:{pushed_sha}"),
                TaskEvent::PrUpdated {
                    head_sha: pushed_sha.clone(),
                },
            )?;
            store.add_pr_update(task_id)?; // pushes count against the budget
            store.set_pr_url(
                task_id,
                &format!(
                    "https://github.com/{}/{}/pull/{pr_number}",
                    cfg.github.owner, cfg.github.repo
                ),
            )?;
            writeln!(
                out,
                "task {task_id}: pushed {pushed_sha} onto PR #{pr_number}"
            )?;
            cleanup_containers(&launched);
            return Ok(StepOutcome::PrCreated);
        }
    }
    let pr = match gh.find_open_pr(&cfg.github.owner, &cfg.github.repo, &branch)? {
        Some(open) => {
            writeln!(
                out,
                "task {task_id}: adopting open PR #{open_number}",
                open_number = open.number
            )?;
            open
        }
        None => gh.create_pr(
            &cfg.github.owner,
            &cfg.github.repo,
            &title,
            &branch,
            &cfg.base_branch,
            &pr_body(&plan.body, &evidence, &plan.hash),
        )?,
    };
    let appended = rec.record_keyed(
        &format!("pr:{task_id}:{}", pr.number),
        TaskEvent::PrCreated {
            pr_number: pr.number,
            head_sha: pr.head_sha.clone(),
        },
    )?;
    if appended {
        store.add_pr_update(task_id)?; // the PR counts against the budget (12A §10)
    }
    store.set_pr_url(
        task_id,
        &format!(
            "https://github.com/{}/{}/pull/{}",
            cfg.github.owner, cfg.github.repo, pr.number
        ),
    )?;
    cleanup_containers(&launched);
    Ok(StepOutcome::PrCreated)
}

/// One implementer attempt behind the dispatch budget gate: attempt
/// numbering comes from durable run rows (identity across restarts), the
/// run row opens BEFORE the container launches so an interrupted attempt is
/// recoverable rather than invisible, and every finish closes the row with
/// its accounting — including a bad verdict, which genuinely FAILS the run
/// (12A §4: exited-0-but-unparseable is `Failed`, kind `Agent`).
enum AttemptOutcome {
    /// The run completed and its verdict parsed.
    Done { verdict: ImplementerVerdict },
    /// A budget spent: `BudgetExhausted` (or its Approved-state routing,
    /// see [`escalate_budget`]) recorded with its summary row; nothing
    /// launched.
    Escalated,
}

// Fixed-sequence private helper: every argument is a distinct dependency
// one attempt needs; bundling them would only rename the plumbing.
#[allow(clippy::too_many_arguments)]
fn run_implementer_attempt(
    store: &Store,
    rec: &Recorder,
    omp: &mut OmpAdapter,
    cfg: &RepoConfig,
    traces_dir: &Path,
    task_id: u64,
    worktree: &Path,
    prompt_text: &str,
    tier: RiskTier,
    launched: &mut Vec<String>,
) -> Result<AttemptOutcome, FlowError> {
    let attempt = store.next_attempt(task_id, "implementer")?;
    let run_id = format!("factory-task{task_id}-implementer-{attempt}");
    // Budget check BEFORE dispatch (12A §10): a spent budget escalates and
    // launches nothing — never start an agent the caps have no room for.
    if let Some(name) = budget_exhausted(store, task_id, tier)? {
        escalate_budget(store, task_id, name, &run_id)?;
        return Ok(AttemptOutcome::Escalated);
    }
    store.start_run(task_id, &run_id, attempt, "implementer")?;
    rec.record_keyed(
        &format!("impl:{run_id}"),
        TaskEvent::ImplementationStarted {
            run_id: run_id.clone(),
        },
    )?;
    let launch = implementer_launch(cfg, traces_dir, task_id, worktree, attempt as u32)?;
    launched.push(launch.container_name.clone());
    // `Err` here (launch/io) leaves the run row `running`: the worker
    // closes it as interrupted and retries next tick (12A §5).
    let result = omp.run_role(&launch, prompt_text, AGENT_TIMEOUT_SECS)?;
    let tokens = result.usage.tokens as i64;
    let tool_calls = result.usage.tool_calls as i64;
    let trace = result.tool_trace_path.as_str();
    match result.status {
        RunStatus::Completed => {
            store.finish_run(
                &run_id,
                RunStatusName::Completed,
                None,
                Some(trace),
                Some(tokens),
                Some(tool_calls),
            )?;
            // Usage-bearing event: re-check before the next dispatch (the
            // fixer batch below or next tick's attempt).
            if let Some(name) = budget_exhausted(store, task_id, tier)? {
                escalate_budget(store, task_id, name, &run_id)?;
                return Ok(AttemptOutcome::Escalated);
            }
            let verdict = match parse_implementer(&result.output) {
                Ok(v) => v,
                Err(_) => {
                    // A completed process with an unusable verdict failed
                    // for real; close the row as failed WITH its accounting
                    // (budgets still count the attempt), then hand the
                    // event mapping to the worker.
                    store.finish_run(
                        &run_id,
                        RunStatusName::Failed,
                        Some(&serde_json::to_string(&FailureKind::Agent)?),
                        Some(trace),
                        Some(tokens),
                        Some(tool_calls),
                    )?;
                    return Err(FlowError::AgentRun {
                        run_id,
                        failed: true,
                    });
                }
            };
            Ok(AttemptOutcome::Done { verdict })
        }
        RunStatus::Failed => {
            store.finish_run(
                &run_id,
                RunStatusName::Failed,
                Some(&serde_json::to_string(&FailureKind::Agent)?),
                Some(trace),
                Some(tokens),
                Some(tool_calls),
            )?;
            Err(FlowError::AgentRun {
                run_id,
                failed: true,
            })
        }
        RunStatus::Interrupted => {
            store.finish_run(
                &run_id,
                RunStatusName::Interrupted,
                Some(&serde_json::to_string(&InterruptReason::ProcessExit {
                    code: None,
                })?),
                Some(trace),
                Some(tokens),
                Some(tool_calls),
            )?;
            Err(FlowError::AgentRun {
                run_id,
                failed: false,
            })
        }
    }
}

/// The first exhausted budget for the task's tier, if any. Tier comes from
/// the plan row's stored tier (contract: default tier 1 when unparseable —
/// in practice the column is always `enc(RiskTier)`).
pub(crate) fn budget_exhausted(
    store: &Store,
    task_id: u64,
    tier: RiskTier,
) -> Result<Option<&'static str>, FlowError> {
    let usage = store.usage(task_id)?;
    let budgets = default_budgets();
    let caps = match tier {
        RiskTier::Tier1 => &budgets.0,
        RiskTier::Tier2 => &budgets.1,
        RiskTier::Tier3 => &budgets.2,
    };
    Ok(usage.first_exhausted(caps))
}

/// Record budget exhaustion + its decision packet. From
/// `Implementing`/`ChecksAndReview` the `BudgetExhausted` event IS the
/// escalation (`apply` saves `pre_escalation` and parks); from `Approved`
/// those arms are illegal, so the taxonomy's any-state route is an
/// `AgentRunFailed` whose `BudgetExhaustion` kind decides escalate — the
/// same move M1's planner loop cap made. `planned_run_id` names the launch
/// the gate just refused.
pub(crate) fn escalate_budget(
    store: &Store,
    task_id: u64,
    name: &str,
    planned_run_id: &str,
) -> Result<(), FlowError> {
    let usage = store.usage(task_id)?;
    match store.project(task_id)?.state {
        TaskState::Implementing | TaskState::ChecksAndReview => {
            store.record(
                task_id,
                &TaskEvent::BudgetExhausted {
                    budget: name.to_string(),
                },
                &format!("budget:{task_id}:{name}"),
            )?;
        }
        _ => {
            store.record(
                task_id,
                &TaskEvent::AgentRunFailed {
                    run_id: planned_run_id.to_string(),
                    kind: FailureKind::BudgetExhaustion,
                },
                &format!("escalated:{task_id}:budget_cap:{}", usage.agent_invocations),
            )?;
        }
    }
    let events = store.replay(task_id)?;
    let summary = crate::worker::escalation_summary(
        EscalationReason::BudgetCap,
        &[format!(
            "budget `{name}` exhausted: used {}",
            budget_usage_note(&usage, name)
        )],
        &events,
    );
    store.write_escalation(task_id, "budget_cap", &summary)?;
    Ok(())
}

/// `used` side of an exhaustion line: the named budget's usage number.
fn budget_usage_note(usage: &factory_core::budget::Usage, name: &str) -> String {
    match name {
        "tokens" => format!("{} tokens", usage.tokens),
        "wall_clock" => format!("{} s wall clock", usage.wall_clock_secs),
        "agent_invocations" => format!("{} agent invocations", usage.agent_invocations),
        "tool_calls" => format!("{} tool calls", usage.tool_calls),
        "ci_reruns" => format!("{} CI reruns", usage.ci_reruns),
        "pr_updates" => format!("{} PR updates", usage.pr_updates),
        "review_rounds" => format!("{} review rounds", usage.review_rounds),
        _ => format!("{} dollars", usage.dollars_cents),
    }
}

/// Stored plan tier back to `RiskTier`; anything unparseable defaults to
/// the tightest cap (tier 1) rather than silently loosening enforcement.
pub(crate) fn plan_tier(plan: &PlanRow) -> RiskTier {
    map_tier(&plan.tier).unwrap_or(RiskTier::Tier1)
}

/// The task prompt lives in the log, not in memory: the genesis
/// `TaskCreated` row carries it (12A §1).
fn task_prompt(store: &Store, task_id: u64) -> Result<String, FlowError> {
    store
        .replay(task_id)?
        .iter()
        .rev()
        .find_map(|r| match &r.event {
            TaskEvent::TaskCreated { prompt, .. } if !prompt.is_empty() => Some(prompt.clone()),
            _ => None,
        })
        .ok_or_else(|| {
            FlowError::Plan(format!(
                "task {task_id}: log carries no TaskCreated prompt to bind implementation to"
            ))
        })
}

/// The commit/PR subject line derived from the plan body: first prose line
/// after the heading (M1's rule, byte-identical).
fn approved_first_summary_line(body: &str) -> String {
    body.lines()
        .find(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .unwrap_or("")
        .to_string()
}

/// The acceptance lines of an assembled/extended plan body, so a drift
/// re-insert keeps the stored row's `acceptance_criteria` column honest.
pub(crate) fn parse_acceptance_criteria(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in body.lines() {
        if line.trim() == "## Acceptance criteria" {
            inside = true;
        } else if line.trim_start().starts_with("## ") {
            inside = false;
        } else if inside {
            if let Some(item) = line.trim().strip_prefix("- ") {
                out.push(item.to_string());
            }
        }
    }
    out
}

/// The approved plan binding the interactive half hands up: the hash the
/// implementation must stay bound to (the body itself lives in the
/// `plan_versions` row `drive_implementation` reads).
struct ApprovedPlan {
    hash: String,
}

enum ApprovalPhase {
    Approved(ApprovedPlan),
    Finished(RunOutcome),
}

/// The planning half: planner runs, Q&A cycles, plan assembly (every
/// version persisted as a `plan_versions` row, hash-bound), terminal
/// approval via `store.approve_plan` — the same transactional path the
/// daemon-mode `factory approve` uses, so an approval is recorded exactly
/// once either way. Asks and change-cycles share the `MAX_PLAN_CYCLES`
/// budget; exhausting it parks the task in Escalated rather than looping
/// the model.
// Fixed-sequence private helper: every argument is a distinct dependency
// the planning loop needs; bundling them would only rename the plumbing.
#[allow(clippy::too_many_arguments)]
fn plan_and_approve(
    cfg: &RepoConfig,
    prompt: &str,
    omp: &mut OmpAdapter,
    store: &Store,
    prompts_dir: &Path,
    traces_dir: &Path,
    rec: &mut Recorder,
    input: &mut impl BufRead,
    out: &mut impl Write,
    launched: &mut Vec<String>,
) -> Result<ApprovalPhase, FlowError> {
    rec.record(
        "task_created",
        TaskEvent::TaskCreated {
            prompt: prompt.into(),
            repo: cfg.name.clone(),
        },
    )?;
    let first_run = format!("factory-task{}-planner-1", rec.task_id);
    rec.record(
        "planning_started",
        TaskEvent::PlanningStarted { run_id: first_run },
    )?;
    let role_prompt = read_prompt_file(prompts_dir, "planner.md")?;
    let mut transcript: Vec<(String, String)> = Vec::new();
    let mut change_notes: Vec<String> = Vec::new();
    let mut cycles: u64 = 0;
    let mut version: u64 = 0;

    loop {
        let seq = version + cycles + 1;
        let launch = planner_launch(cfg, traces_dir, rec.task_id, seq)?;
        launched.push(launch.container_name.clone());
        let mut text = format!(
            "{role_prompt}\n\n## Task\n\n{prompt}\n\n## Repo\n\nname: `{}`\nbase branch: `{}`",
            cfg.name, cfg.base_branch
        );
        if !transcript.is_empty() {
            text.push_str("\n\n## Clarification transcript\n");
            for (q, a) in &transcript {
                text.push_str(&format!("\nQ: {q}\nA: {a}\n"));
            }
        }
        if !change_notes.is_empty() {
            text.push_str("\n\n## Human change requests (latest plan was rejected with these)\n");
            for n in &change_notes {
                text.push_str(&format!("\n- {n}\n"));
            }
        }
        let result = omp.run_role(&launch, &text, AGENT_TIMEOUT_SECS)?;
        if result.status != RunStatus::Completed {
            return Err(FlowError::Agent(RuntimeError::Launch(format!(
                "planner run {} finished as {:?} (trace {})",
                launch.container_name, result.status, result.tool_trace_path
            ))));
        }
        let verdict = parse_planner(&result.output)?;
        if verdict.status == "ask" {
            if cycles >= MAX_PLAN_CYCLES {
                // `Escalated` is illegal from Planning/Planning-answer states;
                // the taxonomy's route there from any state is a run failure
                // whose kind decides escalate (12A). Loop exhaustion is a
                // budget event, so BudgetExhaustion is the honest kind.
                rec.record(
                    "planner_run_failed",
                    TaskEvent::AgentRunFailed {
                        run_id: launch.container_name.clone(),
                        kind: FailureKind::BudgetExhaustion,
                    },
                )?;
                cleanup_containers(launched);
                return Ok(ApprovalPhase::Finished(RunOutcome {
                    pr: None,
                    state: rec.state()?,
                    plan_hash: String::new(),
                    pr_url: String::new(),
                }));
            }
            cycles += 1;
            rec.record(
                "ask_pending",
                TaskEvent::AskPending {
                    run_id: launch.container_name.clone(),
                },
            )?;
            let answers = collect_answers(&verdict.questions, input, out)?;
            for (q, a) in verdict.questions.iter().zip(answers) {
                transcript.push((q.clone(), a));
            }
            rec.record(
                "answered",
                TaskEvent::Answered {
                    actor: "human".into(),
                },
            )?;
            continue;
        }

        // status == "plan": assemble the approval-bound body.
        let tier = map_tier(verdict.tier.as_deref().unwrap_or(""))?;
        let summary = verdict.summary.clone().unwrap_or_default();
        let scope_paths = verdict.scope_paths.clone().unwrap_or_default();
        let protected = verdict.protected_path_decls.clone().unwrap_or_default();
        let criteria = verdict.acceptance_criteria.clone().unwrap_or_default();
        if scope_paths.is_empty() || criteria.is_empty() {
            return Err(FlowError::Plan(
                "plan verdict carries no scope_paths or acceptance_criteria".into(),
            ));
        }
        version += 1;
        let body = assemble_plan_md(&summary, &scope_paths, &protected, &criteria);
        let hash = hash_body(&body);
        // The plan body becomes a stored row BEFORE it is an event: approval
        // binds to `(row id, hash)` and the daemon reads the implementation
        // contract from storage, never from this process's memory.
        let plan_id =
            store.insert_plan_version(rec.task_id, &hash, &body, tier, &scope_paths, &criteria)?;
        rec.record_keyed(
            &format!("plan_generated:{}:{plan_id}", rec.task_id),
            TaskEvent::PlanGenerated {
                plan_version_id: plan_id,
                hash: hash.clone(),
                tier,
            },
        )?;
        writeln!(
            out,
            "\n----- plan v{version} (tier {tier:?}, hash `{hash}`) -----\n{body}"
        )?;
        match approval_loop(input, out)? {
            Approval::Approve => {
                // The same transactional path `factory approve` uses:
                // approvals row + `PlanApproved` under the canonical
                // `plan_approved:{task}:{version}` key, so a later CLI
                // approval finds nothing pending — never a second event.
                if !store.approve_plan(rec.task_id, "human")? {
                    return Err(FlowError::Plan(format!(
                        "task {}: plan v{plan_id} left pending before approval",
                        rec.task_id
                    )));
                }
                return Ok(ApprovalPhase::Approved(ApprovedPlan { hash }));
            }
            Approval::Reject => {
                rec.record(
                    "plan_rejected",
                    TaskEvent::PlanRejected {
                        plan_version_id: plan_id,
                        actor: "human".into(),
                    },
                )?;
                cleanup_containers(launched);
                return Ok(ApprovalPhase::Finished(RunOutcome {
                    pr: None,
                    state: rec.state()?,
                    plan_hash: hash,
                    pr_url: String::new(),
                }));
            }
            Approval::Changes(notes) => {
                if cycles >= MAX_PLAN_CYCLES {
                    rec.record(
                        "planner_run_failed",
                        TaskEvent::AgentRunFailed {
                            run_id: format!("factory-task{}-planner-{seq}", rec.task_id),
                            kind: FailureKind::BudgetExhaustion,
                        },
                    )?;
                    cleanup_containers(launched);
                    return Ok(ApprovalPhase::Finished(RunOutcome {
                        pr: None,
                        state: rec.state()?,
                        plan_hash: hash,
                        pr_url: String::new(),
                    }));
                }
                cycles += 1;
                change_notes.push(notes);
                rec.record(
                    "changes_requested",
                    TaskEvent::ChangesRequested {
                        plan_version_id: plan_id,
                    },
                )?;
                continue;
            }
        }
    }
}

pub(crate) fn read_prompt_file(prompts_dir: &Path, name: &str) -> Result<String, FlowError> {
    let path = prompts_dir.join(name);
    std::fs::read_to_string(&path).map_err(|e| {
        FlowError::Io(std::io::Error::new(
            e.kind(),
            format!("{}: {e}", path.display()),
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn planning_keys_survive_a_second_task() {
        // Live bug (task 2, 2026-11-30): `dedup_key` is globally UNIQUE, so a
        // bare step counter made the SECOND task's `PlanningStarted` collide
        // with the FIRST task's — deduped silently (record drops the bool),
        // the planning flow advanced with state still Received and died on
        // Received-rejects-PlanGenerated. Keys must carry the task id.
        let path = std::env::temp_dir().join(format!(
            "factory-flow-test-{}-planningkeys.sqlite3",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("open");
        let t1 = store.create_task("first", "discordmod").expect("t1");
        let t2 = store.create_task("second", "discordmod").expect("t2");
        let mut r1 = Recorder::new(store.clone(), t1);
        r1.record(
            "planning_started",
            TaskEvent::PlanningStarted {
                run_id: format!("factory-task{t1}-planner-1"),
            },
        )
        .expect("r1");
        let mut r2 = Recorder::new(store.clone(), t2);
        r2.record(
            "planning_started",
            TaskEvent::PlanningStarted {
                run_id: format!("factory-task{t2}-planner-1"),
            },
        )
        .expect("r2");
        assert_eq!(
            store.project(t2).expect("project").state,
            TaskState::Planning,
            "the second task's planning event must land under its own task id"
        );
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn ask_loop_terminates_after_answering_every_question() {
        // The injectable half of the ask cycle: one line per question, in
        // order, then the terminal is done — no dangling reads.
        let questions = s(&["which endpoint?", "any auth changes?"]);
        let mut input = BufReader::new(&b"login\nno\nignored"[..]);
        let mut out = Vec::new();
        let answers = collect_answers(&questions, &mut input, &mut out).expect("answers");
        assert_eq!(answers, s(&["login", "no"]));
        let printed = String::from_utf8(out).expect("utf8");
        assert!(printed.contains("which endpoint?") && printed.contains("1/2"));
    }

    #[test]
    fn prompt_line_strips_newlines_and_dies_on_eof() {
        let mut input = BufReader::new(&b"hello\r\n"[..]);
        let mut out = Vec::new();
        assert_eq!(prompt_line(&mut input, &mut out).expect("line"), "hello");
        let mut empty = BufReader::new(&[][..]);
        assert!(matches!(
            prompt_line(&mut empty, &mut out),
            Err(FlowError::Stdin)
        ));
    }

    #[test]
    fn approval_loop_reprompts_on_unknown_input_until_a_real_decision() {
        let mut input = BufReader::new(&b"maybe\nREJECT\n"[..]);
        let mut out = Vec::new();
        assert_eq!(
            approval_loop(&mut input, &mut out).expect("decision"),
            Approval::Reject
        );
        let printed = String::from_utf8(out).expect("utf8");
        assert!(printed.contains("unrecognized input"));
    }

    #[test]
    fn approval_lines_parse() {
        assert_eq!(parse_approval("approve"), Some(Approval::Approve));
        assert_eq!(parse_approval("  Reject "), Some(Approval::Reject));
        assert_eq!(
            parse_approval("changes rename the flag first"),
            Some(Approval::Changes("rename the flag first".into()))
        );
        assert_eq!(parse_approval("changes"), None);
        assert_eq!(parse_approval("lgtm"), None);
        assert_eq!(parse_approval(""), None);
    }

    #[test]
    fn confirm_reprompts_until_y_or_n() {
        let mut input = BufReader::new(&b"huh?\nY\n"[..]);
        let mut out = Vec::new();
        assert!(confirm(&mut input, &mut out, "extend scope?").expect("confirm"));
    }

    #[test]
    fn tier_maps_three_and_rejects_everything_else() {
        assert_eq!(map_tier("tier1").expect("t1"), RiskTier::Tier1);
        assert_eq!(map_tier("Tier2").expect("t2"), RiskTier::Tier2);
        assert_eq!(map_tier("tier3").expect("t3"), RiskTier::Tier3);
        assert!(matches!(map_tier("tier4"), Err(FlowError::Plan(_))));
        assert!(matches!(map_tier(""), Err(FlowError::Plan(_))));
    }

    #[test]
    fn assemble_plan_md_is_stable_and_carries_the_bound_content() {
        let scope = s(&["src/api/**"]);
        let protected = s(&["Dockerfile"]);
        let criteria = s(&["cargo test green"]);
        let a = assemble_plan_md("add a field", &scope, &protected, &criteria);
        let b = assemble_plan_md("add a field", &scope, &protected, &criteria);
        assert_eq!(hash_body(&a), hash_body(&b));
        assert_eq!(hash_body(&a).len(), 64);
        assert!(a.contains("add a field") && a.contains("src/api/**") && a.contains("Dockerfile"));
        assert!(a.contains("cargo test green"));
        let no_protected = assemble_plan_md("x", &scope, &[], &criteria);
        assert!(no_protected.contains("- none"));
        assert_ne!(hash_body(&a), hash_body(&no_protected));
    }

    #[test]
    fn plan_cycle_cap_is_three() {
        // The planner loop keeps `cycles` and compares `>= MAX_PLAN_CYCLES`
        // on the 4th ask/change; pin the number itself.
        assert_eq!(MAX_PLAN_CYCLES, 3);
    }

    #[test]
    fn check_failures_get_one_fixer_batch_then_escalate() {
        let red = vec![0usize];
        assert_eq!(decide_after_check_fail(&[], false), CheckDecision::Pass);
        assert_eq!(decide_after_check_fail(&red, false), CheckDecision::Fix);
        assert_eq!(decide_after_check_fail(&red, true), CheckDecision::Escalate);
        assert_eq!(
            decide_after_check_fail(&[1, 2], true),
            CheckDecision::Escalate
        );
    }

    #[test]
    fn tail_keeps_the_end_on_a_char_boundary() {
        let big = "x".repeat(10_000);
        assert_eq!(tail_str(&big, 8 * 1024).len(), 8 * 1024);
        assert_eq!(tail_str("short", 8 * 1024), "short");
        let utf8 = "é".repeat(6000); // 2 bytes per char
        let t = tail_str(&utf8, 1001); // odd byte cut lands inside a char
        assert!(t.starts_with('é') && t.len() <= 1001 && t.len() >= 1000);
    }
}
