//! The M1 thin slice: one synchronous prompt-to-PR run, terminal-driven.
//! `run_task` is the deterministic spine — every step it takes is an event
//! through the store first (abort on any illegal transition), side effects
//! second. Agents only propose; approval, scope, checks, push, and the PR
//! belong to this function.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use factory_agent::{
    parse_implementer, parse_planner, OmpAdapter, OmpLaunch, RunStatus, RuntimeError,
};
use factory_core::event::{EscalationReason, FailureKind, TaskEvent};
use factory_core::plan::{hash_body, scope_drift};
use factory_core::repo::RepoConfig;
use factory_core::state::{TaskState, TransitionError};
use factory_core::tier::RiskTier;
use factory_exec::{CacheVolume, DockerSandbox, ExecError, Mount, NetworkPolicy, TaskSpec};
use factory_github::{pr_body, GitHub, PrHead};
use factory_store::{MemoryLog, StoreError};

/// Hard loop cap for the planner Q&A + plan-change cycle (v0 §8): the 4th
/// round asks a human, not the model, to resolve it.
pub const MAX_PLAN_CYCLES: u64 = 3;
/// Wall-time cap handed to `omp --max-time` per agent run.
pub const AGENT_TIMEOUT_SECS: u64 = 1800;
/// How much failing-check stderr a fixer batch sees.
pub const CHECK_TAIL_BYTES: usize = 8 * 1024;

/// Everything `run_task` touches that isn't the repo config: the event log
/// (its seeded `TaskCreated` carries the task id), the agent adapter, the
/// GitHub client, the ssh identity for daemon-side pushes, and the two host
/// directories (role prompts, run traces).
pub struct Deps {
    pub log: MemoryLog,
    pub omp: OmpAdapter,
    pub gh: GitHub,
    pub ssh_key: PathBuf,
    pub known_hosts: PathBuf,
    pub prompts_dir: PathBuf,
    pub traces_dir: PathBuf,
}

/// What a finished run produced. `pr`/`pr_url` are empty for the non-PR
/// endings (rejected, escalated); `state` is the projected log state, so the
/// caller's exit code is derived, never narrated.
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
    #[error("github: {0}")]
    Github(#[from] factory_github::GhError),
    #[error("unusable plan verdict: {0}")]
    Plan(String),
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

fn env_or(name: &str, default: &str) -> PathBuf {
    std::env::var(name)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(default))
}

/// The recon-pinned container env for agent runs. PATH/HOME/
/// PI_CODING_AGENT_DIR ride in via `factory_agent::DEFAULT_ENV`; these two
/// are the flow's additions, both inside the registry allowlist.
/// `CARGO_TARGET_DIR=/tmp/omp-target` keeps `target/` out of the worktree so
/// `commit_all` can never stage build artifacts.
fn agent_env() -> Vec<(String, String)> {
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

fn agent_mounts(traces_dir: &Path, task_id: u64) -> Result<Vec<Mount>, FlowError> {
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

/// The run's event recorder: `m1:<step>:<event-name>` dedup keys, and a
/// rejected transition aborts the flow (the event was not written).
struct Recorder<'a> {
    log: &'a mut MemoryLog,
    task_id: u64,
    step: u32,
}

impl Recorder<'_> {
    fn record(&mut self, name: &str, event: TaskEvent) -> Result<(), FlowError> {
        self.step += 1;
        let key = format!("m1:{}:{name}", self.step);
        match self.log.record(self.task_id, event, &key) {
            Ok(_) => Ok(()),
            Err(StoreError::Transition(t)) => Err(FlowError::Transition(t)),
            Err(e) => Err(FlowError::Store(e)),
        }
    }

    fn state(&self) -> TaskState {
        self.log.state()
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

fn check_spec(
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
    }
}

/// Run every registered check; returns the indices that exited non-zero.
/// Every check always runs (a full red picture beats a fail-fast peek at the
/// cost of context — the fixer sees all of it in its batch prompt).
fn run_checks(
    cfg: &RepoConfig,
    task_id: u64,
    worktree: &Path,
    launched: &mut Vec<String>,
    out: &mut impl Write,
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

/// Run an implementer role and keep its container on the cleanup list.
fn implementer_run(
    omp: &mut OmpAdapter,
    launch: &OmpLaunch,
    prompt_text: &str,
    launched: &mut Vec<String>,
) -> Result<String, FlowError> {
    launched.push(launch.container_name.clone());
    let result = omp.run_role(launch, prompt_text, AGENT_TIMEOUT_SECS)?;
    match result.status {
        RunStatus::Completed => Ok(result.output),
        RunStatus::Interrupted => Err(FlowError::Agent(RuntimeError::Launch(format!(
            "implementer run {} interrupted",
            launch.container_name
        )))),
        RunStatus::Failed => Err(FlowError::Agent(RuntimeError::Launch(format!(
            "implementer run {} exited non-zero (trace {})",
            launch.container_name, result.tool_trace_path
        )))),
    }
}

/// prompt in, PR out. The whole M1 sequence, one pass, no daemon:
/// plan Q&A -> approval -> worktree -> implementer -> checks -> drift ->
/// push -> PR. Terminal decisions (answers, approval, drift confirm) read
/// the process stdin; everything the human sees is written to `out`.
pub fn run_task(
    cfg: &RepoConfig,
    prompt: &str,
    deps: &mut Deps,
    out: &mut impl Write,
) -> Result<RunOutcome, FlowError> {
    // Destructure once so the log borrow (held by `rec`) never collides with
    // the adapter/client borrows the phases take independently.
    let Deps {
        log,
        omp,
        gh,
        ssh_key,
        known_hosts,
        prompts_dir,
        traces_dir,
    } = deps;
    let task_id = log.events.first().map(|r| r.task_id).unwrap_or(0);
    let mut rec = Recorder {
        log,
        task_id,
        step: 0,
    };
    let mut launched: Vec<String> = Vec::new();
    let stdin = std::io::stdin();
    let mut input = stdin.lock();

    let approved = match plan_and_approve(
        cfg,
        prompt,
        omp,
        prompts_dir,
        traces_dir,
        &mut rec,
        &mut input,
        out,
        &mut launched,
    )? {
        ApprovalPhase::Approved(a) => a,
        ApprovalPhase::Finished(o) => return Ok(o),
    };
    let plan_hash = approved.hash.clone();

    // Worktree, then one implementer run bound to the approved hash.
    factory_git::fetch_ssh(&cfg.checkout, &cfg.github.ssh_url(), ssh_key, known_hosts)?;
    let worktree = factory_git::create_worktree(
        &cfg.checkout,
        &cfg.worktrees_root,
        &cfg.name,
        task_id,
        &cfg.base_branch,
    )?;
    rec.record(
        "worktree_created",
        TaskEvent::WorktreeCreated {
            path: worktree.to_string_lossy().into_owned(),
        },
    )?;
    let base_prompt = read_prompt_file(prompts_dir, "implementer.md")?;
    rec.record(
        "implementation_started",
        TaskEvent::ImplementationStarted {
            run_id: format!("factory-task{task_id}-implementer-1"),
        },
    )?;
    let impl_prompt = format!(
        "{base_prompt}\n\n## Approved plan (hash `{plan_hash}`)\n\n{body}\n\n## Task\n\n{prompt}\n",
        body = approved.body
    );
    let launch = implementer_launch(cfg, traces_dir, task_id, &worktree, 1)?;
    let impl_text = implementer_run(omp, &launch, &impl_prompt, &mut launched)?;
    let verdict = parse_implementer(&impl_text)?;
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
                rec.record(
                    "fixer_started",
                    TaskEvent::ImplementationStarted {
                        run_id: format!("factory-task{task_id}-implementer-2"),
                    },
                )?;
                let fix_prompt =
                    format!("{impl_prompt}\n\n## Check failures — fix exactly these\n\n{report}\n");
                let launch = implementer_launch(cfg, traces_dir, task_id, &worktree, 2)?;
                implementer_run(omp, &launch, &fix_prompt, &mut launched)?;
                failed = run_checks(cfg, task_id, &worktree, &mut launched, out)?;
            }
            CheckDecision::Escalate => {
                rec.record(
                    "escalated",
                    TaskEvent::Escalated {
                        reason: EscalationReason::LoopCap,
                    },
                )?;
                for (i, cmd, tail) in &failed {
                    writeln!(out, "still red — check {i} `{cmd}`:\n{tail}")?;
                }
                cleanup_containers(&launched);
                return Ok(RunOutcome {
                    pr: None,
                    state: rec.state(),
                    plan_hash,
                    pr_url: String::new(),
                });
            }
        }
    }

    // Commit first: scope drift is a committed-tree question (touched_paths
    // diffs `origin/<base>...HEAD`), so the drift gate runs post-commit and
    // only the push waits on it.
    let first_summary_line = approved
        .body
        .lines()
        .find(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .unwrap_or("")
        .to_string();
    factory_git::commit_all(
        &worktree,
        &format!("factory(task-{task_id}): impl — {first_summary_line}"),
    )?;
    let touched = factory_git::touched_paths(&worktree, &cfg.base_branch)?;
    let drift = scope_drift(&approved.scope_paths, &touched);
    if !drift.is_empty() {
        rec.record(
            "scope_drift_detected",
            TaskEvent::ScopeDriftDetected {
                paths: drift.clone(),
            },
        )?;
        writeln!(out, "scope drift — touched outside the approved plan:")?;
        for p in &drift {
            writeln!(out, "  {p}")?;
        }
        if confirm(&mut input, out, "approve the extended scope?")? {
            let body = extend_plan_md(&approved.body, &drift);
            let hash = hash_body(&body);
            let version = approved.version + 1;
            rec.record(
                "plan_generated",
                TaskEvent::PlanGenerated {
                    plan_version_id: version,
                    hash: hash.clone(),
                    tier: approved.tier,
                },
            )?;
            rec.record(
                "plan_approved",
                TaskEvent::PlanApproved {
                    plan_version_id: version,
                    actor: "human".into(),
                },
            )?;
            // Back to Implementing legally: approval ended at Approved and
            // `PrCreated` binds to Implementing only.
            rec.record(
                "implementation_resumed",
                TaskEvent::ImplementationStarted {
                    run_id: format!("factory-task{task_id}-drift-{version}"),
                },
            )?;
        } else {
            rec.record(
                "plan_rejected",
                TaskEvent::PlanRejected {
                    plan_version_id: approved.version,
                    actor: "human".into(),
                },
            )?;
            cleanup_containers(&launched);
            return Ok(RunOutcome {
                pr: None,
                state: rec.state(),
                plan_hash,
                pr_url: String::new(),
            });
        }
    }

    // Daemon-side push with the deploy key (mechanical master-guard inside
    // factory-git), then the PR; `PrCreated` records the sha as GitHub saw
    // it, not what the local repo claims.
    let branch = factory_git::branch_name(task_id);
    factory_git::push_branch(
        &worktree,
        &cfg.github.ssh_url(),
        ssh_key,
        known_hosts,
        &branch,
    )?;
    let title = format!("factory(task-{task_id}): {first_summary_line}");
    let pr = gh.create_pr(
        &cfg.github.owner,
        &cfg.github.repo,
        &title,
        &branch,
        &cfg.base_branch,
        &pr_body(&approved.body, &evidence, &plan_hash),
    )?;
    rec.record(
        "pr_created",
        TaskEvent::PrCreated {
            pr_number: pr.number,
            head_sha: pr.head_sha.clone(),
        },
    )?;
    let pr_url = format!(
        "https://github.com/{}/{}/pull/{}",
        cfg.github.owner, cfg.github.repo, pr.number
    );
    cleanup_containers(&launched);
    Ok(RunOutcome {
        pr: Some(pr),
        state: rec.state(),
        plan_hash,
        pr_url,
    })
}

struct ApprovedPlan {
    version: u64,
    body: String,
    hash: String,
    tier: RiskTier,
    scope_paths: Vec<String>,
}

enum ApprovalPhase {
    Approved(ApprovedPlan),
    Finished(RunOutcome),
}

/// The planning half: planner runs, Q&A cycles, plan assembly, terminal
/// approval. Asks and change-cycles share the `MAX_PLAN_CYCLES` budget;
/// exhausting it parks the task in Escalated rather than looping the model.
// Fixed-sequence private helper: every argument is a distinct dependency
// the planning loop needs; bundling them would only rename the plumbing.
#[allow(clippy::too_many_arguments)]
fn plan_and_approve(
    cfg: &RepoConfig,
    prompt: &str,
    omp: &mut OmpAdapter,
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
                    state: rec.state(),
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
        rec.record(
            "plan_generated",
            TaskEvent::PlanGenerated {
                plan_version_id: version,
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
                rec.record(
                    "plan_approved",
                    TaskEvent::PlanApproved {
                        plan_version_id: version,
                        actor: "human".into(),
                    },
                )?;
                return Ok(ApprovalPhase::Approved(ApprovedPlan {
                    version,
                    body,
                    hash,
                    tier,
                    scope_paths,
                }));
            }
            Approval::Reject => {
                rec.record(
                    "plan_rejected",
                    TaskEvent::PlanRejected {
                        plan_version_id: version,
                        actor: "human".into(),
                    },
                )?;
                cleanup_containers(launched);
                return Ok(ApprovalPhase::Finished(RunOutcome {
                    pr: None,
                    state: rec.state(),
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
                        state: rec.state(),
                        plan_hash: hash,
                        pr_url: String::new(),
                    }));
                }
                cycles += 1;
                change_notes.push(notes);
                rec.record(
                    "changes_requested",
                    TaskEvent::ChangesRequested {
                        plan_version_id: version,
                    },
                )?;
                continue;
            }
        }
    }
}

fn read_prompt_file(prompts_dir: &Path, name: &str) -> Result<String, FlowError> {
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
