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

use crate::gates;
use chrono::Utc;
use factory_agent::{
    parse_implementer, parse_planner, ImplementerVerdict, OmpAdapter, OmpLaunch, RunStatus,
    RuntimeError, VisualEvidence,
};
use factory_core::criterion::{criterion_status, CriterionCheck};
use factory_core::event::{EscalationReason, FailureKind, InterruptReason, Recorded, TaskEvent};
use factory_core::finding::{Finding, FindingClass};
use factory_core::plan::{hash_body, scope_drift};
use factory_core::repo::RepoConfig;
use factory_core::requirement::RequirementRow;
use factory_core::state::{TaskState, TransitionError};
use factory_core::tier::RiskTier;
use factory_exec::{
    CacheVolume, DockerSandbox, EgressDest, EgressSource, ExecError, Mount, NetworkPolicy,
    TaskSpec, SKILLS_CONTAINER_PATH,
};
use factory_github::{
    host_pr_image, pr_body, render_visuals, resolve_gist_token, GitHub, OctoGist, PrHead,
    PrImageAsset, PrVisual,
};
use factory_store::{actor_id, CriterionResult, PlanRow, RunStatusName, Store, StoreError};

/// Hard loop cap for the planner Q&A + plan-change cycle (v0 §8): the 4th
/// round asks a human, not the model, to resolve it.
pub const MAX_PLAN_CYCLES: u64 = 3;
/// Wall-time cap handed to `omp --max-time` per agent run. Raised from
/// 30 minutes to 6h after complex planning runs (multi-crate tasks) were
/// killed mid-exploration at the old cap.
pub const AGENT_TIMEOUT_SECS: u64 = 21600;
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
    /// The runtime model endpoint as a firewall destination (`host:port`
    /// stripped from `FACTORY_LLM_API_BASE`; the egress firewall speaks
    /// bare host literals, 11A §2). The one allowed `RuntimeLlm` entry per
    /// spec; `None` = knob unset = baseline GitHub egress only, which fails
    /// a model call loudly rather than opening a hole.
    pub llm_endpoint: Option<String>,
    /// The daemon's GitHub credential CONTENT (the token-file/env
    /// ladder) — a trace-redaction value (11A §6). Task containers
    /// carry no GitHub credential at all (2026-12-11 audit); the
    /// daemon pushes over the deploy key. Sole exception: the
    /// pr-agent advisor env credential (§10, digest-pinned image),
    /// which never rides this field into a task container.
    pub gh_credential: String,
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
    /// DiscordMod AGENT.MD §9: the PR image asset is missing from the
    /// branch — a hard drive failure, not a soft skip (§9 is absolute:
    /// no asset, no PR). Rides the bounded infra-fault surface:
    /// `record_drive_error`'s `_` arm maps it to in-place retry, then
    /// `Escalated { InfraFault }` at `INFRA_FAULT_BOUND`, same as a
    /// `create_pr` API failure.
    #[error("pr image: {0}")]
    PrImage(String),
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
            "planner question {}/{len}: {}",
            i + 1,
            display_stripped(q),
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

/// YOLO mode (owner directive, `[settings] yolo_mode`): record plan
/// approval without the human gate — the same transactional path
/// `factory approve` uses (approvals row + `PlanApproved` under the
/// canonical key), actor "yolo" so the audit trail names the mode.
/// False = nothing was pending (already approved / no plan row).
pub(crate) fn yolo_approve(
    store: &Store,
    task_id: u64,
    out: &mut impl Write,
) -> Result<bool, FlowError> {
    if !store.approve_plan(task_id, "yolo")? {
        return Ok(false);
    }
    writeln!(
        out,
        "yolo mode: plan auto-approved (actor yolo) — no human gate"
    )?;
    Ok(true)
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
/// the approval binding checkable. The title is the body's FIRST heading:
/// it rides inside the hash, so approving the plan approves the exact
/// PR/commit title that ships ([`plan_title`] reads it back out).
#[allow(clippy::too_many_arguments)]
pub fn assemble_plan_md(
    title: &str,
    summary: &str,
    scope_paths: &[String],
    protected_path_decls: &[String],
    acceptance_criteria: &[String],
    criterion_checks: &[CriterionCheck],
    requirements: &[RequirementRow],
    shared_contracts: &[String],
) -> String {
    let mut md = format!("# {title}\n\n## Plan\n\n{summary}\n\n");
    // P2 plan-format sections (modulation plan §3): the requirement
    // matrix + shared contracts ride INSIDE the hash (the same binding
    // reason as the criterion checks — approving the plan approves
    // exactly the requirements and checks that bind). Rendered only when
    // the verdict carried them: an absent matrix leaves the body
    // byte-identical to the pre-feature shape (the criterion-checks
    // precedent), so existing rows and dark repos are untouched.
    if !requirements.is_empty() {
        md.push_str("## Requirements\n\n");
        for r in requirements {
            md.push_str(&format!("- {}: {}\n", r.id, r.requirement));
        }
        md.push('\n');
    }
    if !shared_contracts.is_empty() {
        md.push_str("## Shared Contracts\n\n");
        for c in shared_contracts {
            md.push_str(&format!("- {c}\n"));
        }
        md.push('\n');
    }
    if !requirements.is_empty() {
        md.push_str("## Acceptance & Verification\n\n");
        for r in requirements {
            md.push_str(&format!("- {} → check: `{}`\n", r.id, r.check));
        }
        md.push('\n');
    }
    md.push_str("## Scope\n\n");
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
    // The bound criterion checks ride INSIDE the hash (8A §3): the
    // orchestrator executes exactly these commands against the pushed
    // head, so approving the plan approves exactly what runs (the same
    // reason the protected-path decls ride the body for the CI judge).
    // Malformed entries — empty or multi-line command, empty criterion —
    // drop deterministically (the visuals precedent: invalid claims drop,
    // never fail the stage); the human sees the assembled body at
    // approval, so any drop is visible in the approval surface. Zero valid
    // entries ⇒ no section ⇒ the body is byte-identical to the no-checks
    // assembly (hash-compatible with existing rows).
    let checks: Vec<&CriterionCheck> = criterion_checks
        .iter()
        .filter(|c| {
            !c.criterion.trim().is_empty()
                && !c.command.trim().is_empty()
                && !c.command.contains('\n')
        })
        .collect();
    if !checks.is_empty() {
        md.push_str("\n## Criterion checks\n\n");
        for c in checks {
            md.push_str(&format!("- {}\n  check: {}\n", c.criterion, c.command));
        }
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

/// The delta body after an UNDECLARED protected-path touch (docs/specs/
/// 11A §3): the approved body verbatim plus a "Protected paths touched"
/// section naming the intersecting files and stating the Tier3 floor —
/// 8A §4 files a protected-path change under "hard to reverse", so the
/// delta version is never approvable at the plan's original tier. The
/// wording is part of the hash: approving this body is approving exactly
/// these files at Tier3.
///
/// `patterns` are the registry `protected_paths` entries the touched files
/// hit ([`factory_verify::matched_protected_patterns`]). They ride as the
/// CI declaration line — `Protected paths: <patterns>` — because the re-check
/// judge (`scripts/check_pr_policy.py`) requires every MATCHED PATTERN as a
/// substring after that marker, and a path list never contains its pattern
/// (`deploy/**` is not a substring of `deploy/docker-compose.yml`): a
/// daemon-generated Tier-3 PR must pass its own re-check (M4-review
/// finding 6). The delta's `protected_path_decls` carry the same patterns
/// (see the gate below), so the PR body built after approval declares them
/// to CI too.
pub fn extend_plan_md_protected(
    body: &str,
    protected_paths: &[String],
    patterns: &[String],
) -> String {
    let mut md = body.trim_end().to_string();
    md.push_str("\n\n## Protected paths touched\n\n");
    for p in protected_paths {
        md.push_str(&format!("- `{p}`\n"));
    }
    let declared = if patterns.is_empty() {
        "none".to_string()
    } else {
        patterns.join(", ")
    };
    md.push_str(&format!(
        "\n{} {declared}\n",
        factory_verify::PROTECTED_DECL_MARKER
    ));
    md.push_str(
        "\nThe implementation touched these registry-protected paths without a \
         declaration in the approved plan version. The approval binding is revoked \
         for the delta (11A §3); this version is forced to Tier3 — protected-path \
         changes are hard to reverse (8A §4) and ride the forced-rollback policy. \
         Approving it approves exactly the files named above.\n",
    );
    md
}

/// Strip terminal controls from model-supplied text before it is
/// printed to the operator's terminal (PR #34 review): questions,
/// plan bodies, and finding rationales are model output — raw
/// ESC/OSC sequences in them must never act on the terminal during
/// the interactive approval flow. Display copy only; stored bodies
/// and hashes are untouched.
pub(crate) fn display_stripped(s: &str) -> String {
    s.chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect()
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
        display_stripped(&f.file),
        f.line,
        display_stripped(&f.reviewer),
        display_stripped(&f.rationale)
    );
    if let Some(fix) = &f.suggested_fix {
        line.push_str(&format!("\n  suggested fix: {}", display_stripped(fix)));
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
/// PI_CODING_AGENT_DIR ride in via `factory_agent::DEFAULT_ENV`; the
/// flow's additions are `GIT_TERMINAL_PROMPT=0` (universal) and — only
/// for cargo repos — `CARGO_TARGET_DIR=/tmp/omp-target`, which keeps
/// `target/` out of the worktree so `commit_all` can never stage build
/// artifacts. A non-cargo repo's env allowlist correctly omits
/// `CARGO_TARGET_DIR`; injecting it there fails spec validation, so the
/// registry's `cargo` flag gates the assignment.
pub(crate) fn agent_env(cargo: bool) -> Vec<(String, String)> {
    let mut env = Vec::with_capacity(2);
    if cargo {
        env.push(("CARGO_TARGET_DIR".into(), "/tmp/omp-target".into()));
    }
    env.push(("GIT_TERMINAL_PROMPT".into(), "0".into()));
    env
}

/// Per-task scratch dir mounted rw at `/agent` (omp needs to write
/// `agent.db` there); the auth files land inside it as read-only files and
/// the shared omp memory root as a read-write subtree (see
/// [`omp_memories_dir`]). `FACTORY_OMP_STATE_DIR` overrides the base —
/// unset/empty keeps the historical `traces_dir/../omp-state` derivation
/// (compose pins it beside the fast disk while traces ride cold storage).
fn agent_scratch_dir(traces_dir: &Path, task_id: u64) -> Result<PathBuf, FlowError> {
    let base = match std::env::var("FACTORY_OMP_STATE_DIR") {
        Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
        _ => traces_dir.parent().unwrap_or(traces_dir).join("omp-state"),
    };
    let dir = base.join(format!("task-{task_id}"));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// The host agent dir's `memories/` root — the local memory backend's
/// artifacts (`MEMORY.md`, `memory_summary.md`, `learned.md`,
/// `skills/`, per-project buckets). Mounted rw at `/agent/memories` so
/// in-container omp (`PI_CODING_AGENT_DIR=/agent`) reads and writes the
/// same tree host sessions consolidate into; the container's own
/// consolidation stays inert (`--no-session` = no session file, so the
/// pipeline skips).
///
/// Sandbox note (11A "privilege escalation" row): a human-approved mount
/// widening — task agents can write host memory. Treated as heuristic
/// context only: injected memory never overrides repo state or user
/// instruction, and the tree is auditable on the host.
/// Created on demand so the bind source exists owner-correct before
/// docker touches it (a missing bind source would be fabricated by the
/// daemon instead). Env: `FACTORY_OMP_MEMORIES`.
fn omp_memories_dir() -> Result<PathBuf, FlowError> {
    let dir = env_or("FACTORY_OMP_MEMORIES", "/home/factory/.omp/agent/memories");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// The Trilium-only slice of a host `mcp.json`: just the
/// `mcpServers.trilium` entry, re-serialized under `mcpServers`. The
/// host file also carries the GitHub PAT (11A §5: a repo-scoped minted
/// token is the only credential a task container may receive) — only
/// the trilium entry crosses into task containers. `None` on any
/// parse/miss shape: Trilium tools are additive context, never a launch
/// requirement (the same philosophy as a missing user AGENTS.md).
fn trilium_only_mcp_json(host_text: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(host_text).ok()?;
    let server = value.get("mcpServers")?.get("trilium")?.clone();
    serde_json::to_string_pretty(&serde_json::json!({ "mcpServers": { "trilium": server } })).ok()
}

/// Stage the Trilium-only MCP config into the per-task scratch as
/// `mcp.json`: the scratch is mounted rw at `/agent` and omp discovers
/// user MCP servers at `<agentDir>/mcp.json` (`PI_CODING_AGENT_DIR`),
/// so no extra mount — and no new `Mount` for `spec_violations` to
/// judge — is needed. Host file per `FACTORY_MCP_JSON` (default
/// `/home/factory/.omp/agent/mcp.json`, the same convention the
/// gist-token resolver reads). Missing/unreadable host config = no
/// Trilium tools in-container; the launch proceeds.
fn write_trilium_mcp_config(scratch: &Path) {
    let host = env_or("FACTORY_MCP_JSON", "/home/factory/.omp/agent/mcp.json");
    let Ok(text) = std::fs::read_to_string(&host) else {
        return;
    };
    if let Some(json) = trilium_only_mcp_json(&text) {
        let dst = scratch.join("mcp.json");
        let _ = std::fs::write(&dst, json);
        // The staged slice carries the Trilium token: owner-only, same as
        // the source — the container reads it as the FILE OWNER, the mode
        // rule of issue #38's staging.
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600));
    }
}

/// The factory-owned tool-disclosure stance (gap 7), pinned explicitly
/// so omp defaults or a host-config change cannot drift it: xdev device
/// mounting ON, `xdevDocs: catalog` — the context-neutral explicit
/// stance. Key names verified against omp 19.0.1's own settings schema:
/// `tools.xdev` (boolean, default true), `tools.xdevDocs` (enum
/// inline|builtins|catalog, default catalog).
///
/// Mode choice is MEASURED, not assumed (2026-12-16, live trivial-launch
/// A/B in the runner container, fixed context = first assistant turn's
/// input+cacheRead): baseline/default 9114 tokens; explicit `catalog`
/// 9114 (identical — the pin reproduces the default); `builtins` 10130
/// (+1016 — it INLINES full built-in tool doc sections, which the
/// default does not); `inline` 12746 (+3632). No mode removes the
/// MCP device catalog/routes section from the system prompt (it renders
/// whenever MCP devices are mounted), so the factory block in the
/// prompt — not a mode pin — is the disclosure surface, and `catalog`
/// is the only pin that keeps the launch context-neutral. `builtins`
/// stays a recorded follow-up: it would pay off only if a future omp
/// stops rendering the catalog alongside it.
///
/// Staged into the per-task `/agent` scratch — a mount every launch
/// already carries — and passed via `--config` only when the launch
/// also carries the disclosure block (the atomic pair, pinned in
/// `factory_agent::build_spec`). No secrets: plain text.
pub(crate) const TOOL_DISCLOSURE_OVERLAY_YML: &str = "\
# Factory tool-disclosure stance (gap 7): xdev device mounting on,
# MCP device docs on demand (catalog is the context-neutral pin —
# measured 2026-12-16; builtins/inline ADD prompt tokens in omp 19.x).
tools:
  xdev: true
  xdevDocs: catalog
";

/// Progressive tool disclosure (gap 7): stage the disclosure stance for
/// one launch. Reads the repo-owned catalog (`prompts_dir/
/// tool-disclosure.md`); on success writes the pinned overlay
/// ([`TOOL_DISCLOSURE_OVERLAY_YML`]) as `disclosure.yml` into the SAME
/// per-task scratch the other `/agent` files stage into, and returns
/// the catalog text as the `OmpLaunch.tool_disclosure` block. Every
/// part is additive: a missing/unreadable/empty catalog stages NOTHING
/// and returns `None`, leaving the launch byte-identical to the
/// pre-disclosure baseline (the same philosophy as a missing host
/// `mcp.json` — disclosure is never a launch requirement).
pub(crate) fn stage_tool_disclosure(
    prompts_dir: &Path,
    traces_dir: &Path,
    task_id: u64,
) -> Option<String> {
    let catalog = std::fs::read_to_string(prompts_dir.join("tool-disclosure.md")).ok()?;
    let catalog = catalog.trim();
    if catalog.is_empty() {
        return None;
    }
    let scratch = agent_scratch_dir(traces_dir, task_id).ok()?;
    std::fs::write(scratch.join("disclosure.yml"), TOOL_DISCLOSURE_OVERLAY_YML).ok()?;
    Some(catalog.to_string())
}

/// Stage one omp config file into the per-task scratch (issue #38): the
/// task container runs as root under `--cap-drop ALL` — no
/// `CAP_DAC_OVERRIDE` — so a read-only bind of the host's 600
/// factory-owned original is an EACCES the moment omp reads its
/// settings. The staged copy is written by the daemon (root) and read by
/// the container's root as the FILE OWNER: mode 0600 root:root gives the
/// container its config with the same host-side confidentiality the bind
/// always had. A missing/unreadable source fails the launch HERE — the
/// old shape (docker fabricating a directory at a missing bind source)
/// only turned into a confusing in-container error.
fn stage_omp_config(src: &Path, scratch: &Path, name: &str) -> Result<(), FlowError> {
    use std::os::unix::fs::PermissionsExt;
    let bytes = std::fs::read(src).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("staging omp config {name} from {}: {e}", src.display()),
        )
    })?;
    let dst = scratch.join(name);
    std::fs::write(&dst, bytes)?;
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

pub(crate) fn agent_mounts(traces_dir: &Path, task_id: u64) -> Result<Vec<Mount>, FlowError> {
    let scratch = agent_scratch_dir(traces_dir, task_id)?;
    write_trilium_mcp_config(&scratch);
    // Issue #38: the omp config files stage INTO the scratch as
    // owner-mode 0600 copies instead of bind-mounting the 600 host
    // originals a cap-dropped root cannot read.
    stage_omp_config(
        Path::new(&env_or(
            "FACTORY_OMP_CONFIG",
            "/home/factory/.omp/agent/config.yml",
        )),
        &scratch,
        "config.yml",
    )?;
    stage_omp_config(
        Path::new(&env_or(
            "FACTORY_OMP_MODELS",
            "/home/factory/.omp/agent/models.yml",
        )),
        &scratch,
        "models.yml",
    )?;
    Ok(vec![
        Mount {
            host: scratch,
            container: "/agent".into(),
            read_only: false,
            repo_store: false,
            skills: false,
        },
        Mount {
            host: omp_memories_dir()?,
            container: "/agent/memories".into(),
            read_only: false,
            repo_store: false,
            skills: false,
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

/// The cargo cache volumes for a repo, gated on its `cargo` flag: a
/// non-cargo repo (e.g. node) gets none — the caches belong to the rust
/// toolchain the flag marks, and mounting them elsewhere is pointless.
/// The user-testing validator (P1.3) rides this with the target volume:
/// its builds write only to `/tmp/omp-target`, never to the read-only
/// worktree. Single source (M4-review nit 23) — no re-inlined volumes.
pub(crate) fn cargo_caches(cfg: &RepoConfig, with_target: bool) -> Vec<CacheVolume> {
    if !cfg.cargo {
        return Vec::new();
    }
    let mut caches = vec![registry_cache(&cfg.name)];
    if with_target {
        caches.push(target_cache(&cfg.name));
    }
    caches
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

/// End of any flow pass, whatever the outcome: launched containers are
/// removed. Task containers carry no credential (2026-12-11 audit), so
/// there is nothing else to clean up.
fn finish_drive(launched: &[String]) -> Result<(), FlowError> {
    cleanup_containers(launched);
    Ok(())
}

/// States whose row already has a PR head recorded by the merge/head
/// observer (`PrUpdated`/`PrCreated` from GitHub), where the drive's
/// `PrCreated` append is INVALID — and redundant, the PR exists on GitHub
/// and its head is in the log. The push-and-PR step treats these as
/// adopted-PR success instead of aborting the drive on the transition
/// error (M4-review finding 14; pinned against `state::apply` in the tests).
fn pr_created_is_superseded(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::PrOpen | TaskState::ChecksAndReview | TaskState::AwaitingMerge
    )
}

/// The one `RuntimeLlm` egress entry for a networked launch (11A §2/§3:
/// the daemon-config model endpoint is a config destination, never
/// agent-chosen; the spec gate caps it at one). Unset knob = empty: the
/// launch keeps baseline GitHub egress only and a model call fails loudly
/// rather than the firewall quietly opening whatever the agent picks.
pub(crate) fn llm_egress(llm_endpoint: Option<&str>) -> Option<EgressDest> {
    llm_endpoint.map(|destination| EgressDest {
        destination: destination.to_string(),
        source: EgressSource::RuntimeLlm,
    })
}

/// The registry-declared build registries AND extra `egress_allow`
/// destinations as `Registry`-tagged egress entries (11A §2: cargo fetches
/// reach exactly the `registries` hosts; `egress_allow` is the same
/// file-declared channel for anything else a repo's builds need — both are
/// `config/repos.toml` policy changes, auditable by source tag; deduped so
/// a host listed twice yields one rule). The user-testing validator (P1.3)
/// rides the FULL list — it builds the app in-container, so its fetches are
/// the implementer's fetches, not the reviewers' read-only ones.
pub(crate) fn registry_egress(cfg: &RepoConfig) -> Vec<EgressDest> {
    let mut entries: Vec<EgressDest> = cfg
        .registries
        .iter()
        .chain(cfg.egress_allow.iter())
        .map(|destination| EgressDest {
            destination: destination.clone(),
            source: EgressSource::Registry,
        })
        .collect();
    entries.dedup_by(|a, b| a.destination == b.destination);
    entries
}

/// The `egress_allow`-only subset of [`registry_egress`]: extra
/// Registry-tagged destinations for launches that must NOT reach the
/// build registries (planner, reviewers — read-only identities whose
/// only non-baseline, non-model destination is Trilium, the memory/
/// notes backend, declared per repo in `config/repos.toml`,
/// human-approved 2026-12-11). The implementer and the bash checks keep
/// the full [`registry_egress`] list.
pub(crate) fn allowlisted_egress(cfg: &RepoConfig) -> Vec<EgressDest> {
    cfg.egress_allow
        .iter()
        .map(|destination| EgressDest {
            destination: destination.clone(),
            source: EgressSource::Registry,
        })
        .collect()
}

/// The primary-checkout mounts a linked worktree's git identity needs
/// (live run 11: without them, git in the container cannot resolve the
/// common dir at `<checkout>/.git/worktrees/task-N` and the agent
/// invents a private store with no origin refs). Every mount sits at
/// exactly its host path (`repo_store: true`).
///
/// Writable shape (implementer only): the checkout base is READ-ONLY,
/// and only the four subtrees in-container git actually writes are
/// re-mounted RW on top — `.git/objects` (new objects),
/// `.git/refs/heads/factory` (this task's branch ref; PR #34 review
/// narrowed from all of `.git/refs` so base/tags cannot move),
/// `.git/logs/refs/heads/factory` (matching reflogs), and this task's
/// own `.git/worktrees/task-<id>` gitdir (index, HEAD).
/// `.git/config` and `.git/hooks` stay under the RO base: the agent
/// can neither plant a hook the daemon would execute on its next
/// commit/merge (2026-12-11 audit, finding 1) nor rewrite the shared
/// config (fsmonitor/filter drivers/ssh command). Read-only roles get
/// the single RO base mount. Precondition: the daemon created the
/// task branch ref before launch (`create_worktree`), so the
/// `factory/` ref directory already exists on the host.
pub(crate) fn checkout_store_mounts(cfg: &RepoConfig, task_id: u64, writable: bool) -> Vec<Mount> {
    let base = Mount {
        host: cfg.checkout.clone(),
        container: cfg.checkout.clone(),
        read_only: true,
        repo_store: true,
        skills: false,
    };
    if !writable {
        return vec![base];
    }
    let mut mounts = vec![base];
    for sub in [
        ".git/objects",
        ".git/refs/heads/factory",
        ".git/logs/refs/heads/factory",
        &format!(".git/worktrees/task-{task_id}"),
    ] {
        let path = cfg.checkout.join(sub);
        mounts.push(Mount {
            host: path.clone(),
            container: path,
            read_only: false,
            repo_store: true,
            skills: false,
        });
    }
    mounts
}

/// The reviewer guide bind (11A §2 "read-only export" row): the guide dir
/// (env knob, default repo-relative) mounted read-only at /review-guide by
/// every reviewer launch. SINGLE SOURCE: `review::reviewer_launch` and the
/// `factory status` preview of the reviewer identity both build from here
/// (M4-review nit: the mount was duplicated and free to drift).
pub(crate) fn review_guide_mount() -> Mount {
    Mount {
        host: env_or(
            "FACTORY_REVIEW_GUIDE_DIR",
            "/home/factory/factory/review-guide",
        ),
        container: "/review-guide".into(),
        read_only: true,
        repo_store: false,
        skills: false,
    }
}

/// The staged-skills bind (P3.10): the factory checkout's curated
/// `skills/` dir (env knob `FACTORY_SKILLS_DIR`, default
/// `/home/factory/factory/skills` — the SAME deployment-plumbing class
/// as `FACTORY_REVIEW_GUIDE_DIR`: it relocates the curated source, it
/// cannot add content beyond what the operator's checkout holds)
/// mounted read-only at `/skills` by every opted-in launch. SINGLE
/// SOURCE for launch + preview, the `review_guide_mount` contract. The
/// catalog the prompt lists is a live fact this pure constructor never
/// sees (the `effective_spec` honest-preview caveat).
pub(crate) fn skills_mount() -> Mount {
    Mount {
        host: env_or("FACTORY_SKILLS_DIR", "/home/factory/factory/skills"),
        container: SKILLS_CONTAINER_PATH.into(),
        read_only: true,
        repo_store: false,
        skills: true,
    }
}

/// One parsed skill package from the staged catalog: the frontmatter
/// `name`/`description` the prompt block lists, plus the package
/// directory name (the `/skills/<package>/SKILL.md` path segment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SkillRef {
    pub name: String,
    pub description: String,
    pub package: String,
}

/// The staged skill set for one launch: the ro `/skills` mount plus the
/// catalog the prompt block lists. `None` (no mount, no block) when the
/// knob dir is missing or holds zero parseable packages — additive
/// knowledge degrades silently, the same philosophy as the user
/// AGENTS.md / mcp.json staging; a mount of a missing host dir would
/// be fabricated empty by docker (the SIBLING PATH RULE trap).
#[derive(Debug, Clone)]
pub(crate) struct StagedSkills {
    pub mount: Mount,
    pub packages: Vec<SkillRef>,
}

/// Strip one layer of matching quotes from a frontmatter value.
fn unquote(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        value[1..value.len() - 1].to_string()
    } else {
        value.to_string()
    }
}

/// The frontmatter `name`/`description` pair of one SKILL.md, or
/// `None` when the file carries no `---`-delimited frontmatter with
/// both values non-empty (the shape `skills/README.md` documents as
/// required). Line-based on purpose: the package format is two flat
/// keys, not a YAML document to validate — unknown keys and comments
/// are skipped, a missing/unterminated frontmatter or an empty value
/// degrades the whole package.
fn skill_frontmatter(text: &str) -> Option<(String, String)> {
    let mut lines = text.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut closed = false;
    for line in lines {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let value = unquote(value.trim());
        match key.trim() {
            "name" if !value.is_empty() => name = Some(value),
            "description" if !value.is_empty() => description = Some(value),
            _ => {}
        }
    }
    if !closed {
        return None;
    }
    Some((name?, description?))
}

/// Scan the staged-skills dir (env knob `FACTORY_SKILLS_DIR`, default
/// the factory checkout's `skills/`): every `<dir>/*/SKILL.md` whose
/// frontmatter yields a non-empty `name` + `description` is one
/// package; unparseable dirs/packages are skipped silently (additive
/// knowledge never fails a launch). `None` when the dir is missing or
/// holds zero parseable packages. Packages sorted by name for
/// determinism (the prompt catalog and the tests pin the order).
pub(crate) fn staged_skills() -> Option<StagedSkills> {
    let dir = env_or("FACTORY_SKILLS_DIR", "/home/factory/factory/skills");
    let entries = std::fs::read_dir(&dir).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    let mut packages: Vec<SkillRef> = Vec::new();
    for d in dirs {
        let Some(pkg) = d.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(d.join("SKILL.md")) else {
            continue;
        };
        let Some((name, description)) = skill_frontmatter(&text) else {
            continue;
        };
        packages.push(SkillRef {
            name,
            description,
            package: pkg.to_string(),
        });
    }
    if packages.is_empty() {
        return None;
    }
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    Some(StagedSkills {
        mount: skills_mount(),
        packages,
    })
}

/// The orchestrator-owned prompt block listing the staged catalog
/// (P3.10): what `/skills` is, one line per package (name,
/// in-container path, description — omp's progressive-disclosure
/// shape: catalog in the prompt, SKILL.md read on demand), and the
/// mechanical bound that makes the set closed: the run pins
/// `--no-skills`, so nothing outside this list — repo skill dirs, host
/// `~/.omp/agent/skills`, `config.yml` — can be discovered or steer the
/// run. `None`/empty catalog ⇒ no block ⇒ prompts byte-identical to
/// the pre-staging shape.
pub(crate) fn skills_prompt_block(packages: &[SkillRef]) -> Option<String> {
    if packages.is_empty() {
        return None;
    }
    let mut block = String::from(
        "## Staged skill packages (orchestrator-owned)\n\n\
         The directory `/skills` is mounted read-only and holds the factory's curated \
         skill packages. Each package is a directory containing `SKILL.md`; when your \
         work falls in a package's domain, read its SKILL.md before proceeding — it is \
         on-demand reference material, not standing instruction.\n\n",
    );
    for p in packages {
        block.push_str(&format!(
            "- {} — {SKILLS_CONTAINER_PATH}/{}/SKILL.md — {}\n",
            p.name, p.package, p.description
        ));
    }
    block.push_str(
        "\nThis list is the complete set of skill packages in this container. The task \
         repo's and the host's skill directories are deliberately NOT discovered (the run \
         pins `--no-skills`), so nothing outside this list can steer the run.\n\n",
    );
    Some(block)
}

/// One planner run: repo checkout read-only at /work, GitHub baseline +
/// the model endpoint egress (11A §3: every networked omp role needs the
/// endpoint; the launch is networked because the planner runs `omp`), the
/// `/agent` scratch plus ro auth files, registry cache warm. No
/// credential of any kind: the planner writes no history.
fn planner_launch(
    cfg: &RepoConfig,
    traces_dir: &Path,
    task_id: u64,
    seq: u64,
    llm_endpoint: Option<&str>,
) -> Result<OmpLaunch, FlowError> {
    let mut mounts = agent_mounts(traces_dir, task_id)?;
    // P3.10 opt-in: the staged skills set rides planner launches too —
    // planning reads the curated ops knowledge the same way.
    if let Some(staged) = staged_skills() {
        mounts.push(staged.mount);
    }
    Ok(OmpLaunch {
        runner_image: cfg.runner_image.clone(),
        worktree: cfg.checkout.clone(),
        worktree_readonly: true,
        mounts,
        env_assignments: agent_env(cfg.cargo),
        cache_volumes: cargo_caches(cfg, false),
        network: NetworkPolicy::GithubOnly,
        egress: llm_egress(llm_endpoint)
            .into_iter()
            .chain(allowlisted_egress(cfg))
            .collect(),
        // Set by the launch call sites (gap 7): `planner_once` stages
        // the disclosure block + overlay; None = baseline launch.
        tool_disclosure: None,
        container_name: format!("factory-task{task_id}-planner-{seq}"),
        // Gap P1.1: the registry `[repos.models]` chain for THIS role —
        // empty vec = host default, no `--model` flag (today's shape).
        models: cfg.model_chain_for_role("planner"),
    })
}

fn implementer_launch(
    cfg: &RepoConfig,
    llm_endpoint: Option<&str>,
    traces_dir: &Path,
    task_id: u64,
    worktree: &Path,
    seq: u32,
) -> Result<OmpLaunch, FlowError> {
    let mut mounts = agent_mounts(traces_dir, task_id)?;
    mounts.extend(checkout_store_mounts(cfg, task_id, true));
    // P3.10 opt-in: the implementer writes code the curated packages
    // describe (make gates, protected paths, staging conventions).
    if let Some(staged) = staged_skills() {
        mounts.push(staged.mount);
    }
    // No credential (2026-12-11 audit): the implementer commits locally
    // on the task branch; the daemon pushes over the deploy key and
    // owns branch/PR/merge. A copied PAT in this container was pure
    // surplus capability — prompt restraint was its only guard.
    let egress = llm_egress(llm_endpoint)
        .into_iter()
        .chain(registry_egress(cfg))
        .collect();
    Ok(OmpLaunch {
        runner_image: cfg.runner_image.clone(),
        worktree: worktree.to_path_buf(),
        worktree_readonly: false,
        mounts,
        env_assignments: agent_env(cfg.cargo),
        cache_volumes: cargo_caches(cfg, true),
        network: NetworkPolicy::GithubOnly,
        egress,
        // Set by the launch call sites (gap 7): `run_implementer_attempt`
        // stages the disclosure block + overlay; None = baseline launch.
        tool_disclosure: None,
        container_name: format!("factory-task{task_id}-implementer-{seq}"),
        // Gap P1.1: the registry chain for the implementer role; the
        // CI-fix batch re-enters through `run_implementer_attempt`, so
        // it inherits the chain for free.
        models: cfg.model_chain_for_role("implementer"),
    })
}

/// Wall-clock bound for one registry check command (2026-12-11 audit):
/// checks previously ran unbounded inside `bash -c`, so agent-written
/// test code that hung wedged the daemon tick loop until a human
/// removed the container (the heartbeat kill set covers agent runs,
/// not checks). `timeout -k 60s` in argv position keeps the bound
/// mechanical: TERM at the bound, KILL 60s later for TERM-proof hangs;
/// either exit is an ordinary red to the check loop.
pub(crate) const CHECK_TIMEOUT_SECS: u64 = 1800;

pub(crate) fn check_spec(
    cfg: &RepoConfig,
    task_id: u64,
    worktree: &Path,
    index: usize,
    command: &str,
) -> TaskSpec {
    let mut env = agent_env(cfg.cargo);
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
        cache_volumes: cargo_caches(cfg, true),
        container_name: format!("factory-task{task_id}-check{index}"),
        worktree_readonly: false,
        // Non-login shell: `bash -lc` re-sources /etc/profile, which
        // resets PATH and hides /usr/local/cargo/bin from every check
        // (live run 9: all checks died with 127). The `timeout` bound
        // rides in argv (see CHECK_TIMEOUT_SECS).
        command: vec![
            "timeout".into(),
            "-k".into(),
            "60".into(),
            CHECK_TIMEOUT_SECS.to_string(),
            "bash".into(),
            "-c".into(),
            command.to_string(),
        ],
        env_assignments: env,
        allow_credential_env: false,
        // 11A §2/§5: checks reach the registry hosts only (no model call,
        // no credential: bash gates never push); the GitHub baseline is
        // always open and never needs declaring.
        egress: registry_egress(cfg),
    }
}

/// The env a BUILT agent spec carries — the exact list
/// [`factory_agent::build_spec`] assembles for every agent launch: both
/// halves now call the SAME [`factory_agent::merge_env_assignments`], so
/// the status preview and the real launch cannot drift (M4-review nit 23;
/// this used to re-implement the merge as an order-preserving append).
/// Only the status preview needs the merged view; real launches hand
/// [`agent_env`] to `build_spec` and let it merge.
fn agent_spec_env(cargo: bool) -> Vec<(String, String)> {
    factory_agent::merge_env_assignments(&agent_env(cargo))
}

/// The EFFECTIVE launch shape of a projected task state — the 11A §8
/// audit surface `factory status` prints ("a human can audit it without
/// reading code"). PURE: no store, no filesystem, no docker; every field
/// derives from the arguments plus the same `env_or` guide-dir knob the
/// real reviewer launch reads. Only DISPATCHING states have a launch
/// identity (12A §9: the daemon dispatches no agents in `HumanTakeover`
/// or terminal states — those return `None`):
///
/// * `Received|Planning|AwaitingAnswer|AwaitingPlanApproval` — the
///   PLANNER identity: repo checkout read-only at `/work`, the ro
///   `/skills` staged-skills mount (P3.10), GitHub baseline + the one
///   model-endpoint egress, no credential.
/// * `Approved|Implementing` — the IMPLEMENTER identity: the same env,
///   cache volumes, network, and egress ([`implementer_launch`] shares
///   [`checkout_store_mounts`] / [`registry_egress`] with the real
///   launch, so the two cannot drift), worktree writable plus the
///   checkout gitdir mounts and the ro `/skills` staged-skills mount
///   (P3.10), and NO credential of any kind (2026-12-11 audit: the
///   daemon pushes over the deploy key).
/// * `PrOpen|ChecksAndReview|AwaitingMerge` — the REVIEWER identity:
///   read-only worktree + read-only checkout and review-guide mounts,
///   model egress, no credential. Reviewers do NOT opt into the
///   staged-skills set this slice (their knowledge channel stays
///   `review-guide`). `review::reviewer_launch` is the ground truth for
///   this row; both build their mounts from the SAME helpers
///   ([`checkout_store_mounts`], [`review_guide_mount`]), so the preview
///   and the launch cannot drift (M4-review nit 23).
///
/// Honest-preview caveats (the SHAPE is exact; these are not live facts):
/// the `/agent` scratch + auth-file mounts derive from the traces-dir knob,
/// which this preview never sees: they are plumbing, not policy, so the
/// preview omits them; the staged-skills catalog is the same class of live
/// fact — `skills_mount()` is the pure constructor, and whether the knob
/// dir exists with parseable packages is judged at launch by
/// [`staged_skills`] (a missing/malformed catalog degrades to no mount,
/// so the preview may show a `/skills` bind the launch drops); the audited
/// fields (worktree, readonly, network, egress, caches, env) are the
/// launch's. `command` is empty because the prompt and timeout are task
/// content status does not have (`spec_violations` judges commands only at
/// launch, never here).
pub fn effective_spec(
    cfg: &RepoConfig,
    llm_endpoint: Option<&str>,
    task_id: u64,
    state: TaskState,
) -> Option<TaskSpec> {
    // The preview identity is the first dispatch (seq/attempt 0); a
    // replayed drive changes only the counter, never the shape.
    let worktree =
        factory_git::worktree_path(&cfg.worktrees_root.to_string_lossy(), &cfg.name, task_id);
    let shape = match state {
        TaskState::Received
        | TaskState::Planning
        | TaskState::AwaitingAnswer
        | TaskState::AwaitingPlanApproval => (
            "planner".to_string(),
            cfg.checkout.clone(),
            true,
            vec![skills_mount()],
            cargo_caches(cfg, false),
            llm_egress(llm_endpoint)
                .into_iter()
                .chain(allowlisted_egress(cfg))
                .collect::<Vec<_>>(),
        ),
        TaskState::Approved | TaskState::Implementing => {
            let mut egress = llm_egress(llm_endpoint).into_iter().collect::<Vec<_>>();
            egress.extend(registry_egress(cfg));
            let mut mounts = checkout_store_mounts(cfg, task_id, true);
            mounts.push(skills_mount());
            (
                "implementer".to_string(),
                worktree,
                false,
                mounts,
                cargo_caches(cfg, true),
                egress,
            )
        }
        TaskState::PrOpen | TaskState::ChecksAndReview | TaskState::AwaitingMerge => {
            let role = cfg
                .reviewers
                .first()
                .cloned()
                .unwrap_or_else(|| "reviewer".into());
            let mut mounts = checkout_store_mounts(cfg, task_id, false);
            mounts.push(review_guide_mount());
            (
                role,
                worktree,
                true,
                mounts,
                Vec::new(),
                llm_egress(llm_endpoint)
                    .into_iter()
                    .chain(allowlisted_egress(cfg))
                    .collect::<Vec<_>>(),
            )
        }
        // `HumanTakeover` (the daemon parks it) and every terminal state
        // dispatch no agents (12A §9): nothing to audit.
        _ => return None,
    };
    let (role, worktree, worktree_readonly, mounts, cache_volumes, egress) = shape;
    let env_assignments = agent_spec_env(cfg.cargo);
    // The same name-only allowlist derivation `build_spec` performs.
    let env_allowlist = env_assignments
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    Some(TaskSpec {
        task_id,
        runner_image: cfg.runner_image.clone(),
        worktree,
        network: NetworkPolicy::GithubOnly,
        env_allowlist,
        mounts,
        cache_volumes,
        container_name: format!("factory-task{task_id}-{role}-0"),
        worktree_readonly,
        command: Vec::new(),
        env_assignments,
        allow_credential_env: false,
        egress,
    })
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
    yolo: bool,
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
        llm_endpoint,
        gh_credential: _,
    } = deps;
    let task_id = *task_id;
    let mut rec = Recorder::new(store.clone(), task_id);
    let mut launched: Vec<String> = Vec::new();
    let stdin = std::io::stdin();
    let mut input = stdin.lock();

    let outcome = match plan_and_approve(
        cfg,
        prompt,
        yolo,
        omp,
        store,
        prompts_dir,
        traces_dir,
        llm_endpoint.as_deref(),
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
    finish_drive(&launched)?;
    Ok(outcome)
}

/// The §9 image asset on the branch (DiscordMod AGENT.MD §9): a recursive
/// scan of `<worktree>/pr-assets/` for `.png`/`.svg` (case-insensitive
/// extension), sorted by repo-relative path, FIRST wins — deterministic
/// across replays (plan decision 7; multiple assets: the first sorted path).
/// The directory absent, empty, or holding only other extensions =>
/// `Ok(None)`; the create_pr arm turns that into [`FlowError::PrImage`] —
/// §9 is absolute: no asset, no PR. `commit_all` runs before the push, so
/// the scan sees exactly what GitHub sees on the branch.
fn pr_image_asset(worktree: &Path) -> Result<Option<PrImageAsset>, FlowError> {
    let root = worktree.join("pr-assets");
    // symlink_metadata, not is_dir: a symlinked pr-assets root would
    // make the daemon read (and gist-upload) files outside the
    // worktree. Entry-level symlinks below the root are already
    // skipped by collect_image_assets' DirEntry::file_type checks.
    match std::fs::symlink_metadata(&root) {
        Ok(m) if m.file_type().is_dir() => {}
        _ => return Ok(None),
    }
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
    collect_image_assets(&root, "pr-assets", &mut candidates)?;
    candidates.sort();
    let Some((repo_path, path)) = candidates.into_iter().next() else {
        return Ok(None);
    };
    // Size cap before the read (PR #34 review): the whole asset loads
    // into daemon memory for the gist upload — an unbounded agent file
    // must not OOM the daemon. Over-cap reads as absent (the drive
    // then fails loud with FlowError::PrImage, naming §9).
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_PR_IMAGE_BYTES) {
        return Ok(None);
    }
    Ok(Some(PrImageAsset {
        repo_path,
        bytes: std::fs::read(&path)?,
    }))
}

/// Upper bound for the §9 gist asset (25 MiB — gist limits are far
/// below this; the cap exists to bound daemon memory, not GitHub's).
const MAX_PR_IMAGE_BYTES: u64 = 25 * 1024 * 1024;

/// Recursive collector for [`pr_image_asset`]: `rel` carries the
/// repo-relative path (both the deterministic sort key and the blob-view
/// fallback path — the §9 spec keeps the original asset path there); the
/// absolute `dir` entry is what the bytes get read from.
fn collect_image_assets(
    dir: &Path,
    rel: &str,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), FlowError> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = format!("{rel}/{name}");
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_image_assets(&path, &rel, out)?;
        } else if file_type.is_file() {
            let is_image = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| {
                    let ext = ext.to_ascii_lowercase();
                    ext == "png" || ext == "svg"
                })
                .unwrap_or(false);
            if is_image {
                out.push((rel, path));
            }
        }
    }
    Ok(())
}

/// Does one patch text carry a secret — by pattern (added lines) or by
/// exact known inventory value (values shorter than 8 chars are prose,
/// never credentials)?
fn scan_patch_for_secrets(patch: &str, inventory: &[String]) -> bool {
    if factory_verify::security_triggers(patch, &[], &[])
        .iter()
        .any(|h| matches!(h, factory_verify::SecurityTrigger::SecretInDiff(_)))
    {
        return true;
    }
    inventory
        .iter()
        .any(|v| v.len() >= 8 && patch.contains(v.as_str()))
}

/// Streaming whole-file secret scan: line by line, so binary or
/// multi-gigabyte touched files are scanned (patterns are line-local)
/// instead of skipped by size. A missing file is a deletion — not a
/// finding; any other I/O error propagates (fail closed).
fn scan_file_for_secrets(path: &Path, inventory: &[String]) -> Result<bool, FlowError> {
    use std::io::BufRead;
    match std::fs::metadata(path) {
        Ok(m) if !m.is_file() => return Ok(false),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    }
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::new(file);
    let mut line_bytes: Vec<u8> = Vec::new();
    loop {
        line_bytes.clear();
        let n = reader.read_until(b'\n', &mut line_bytes)?;
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&line_bytes);
        if !factory_verify::secret_patterns_in_text(&line).is_empty() {
            return Ok(true);
        }
        if inventory
            .iter()
            .any(|v| v.len() >= 8 && line.contains(v.as_str()))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Pre-push secret scan (2026-12-11 audit, reworked in PR #34 review):
/// labels (never values) for secret hits across the whole commit
/// range `origin/<base>..HEAD` — per-commit patches (a credential in
/// an intermediate commit counts even if HEAD removed it; the push
/// publishes full history) plus a streaming whole-file pass over
/// touched files (binary diffs carry no added lines). Known inventory
/// values (the redaction inventory + daemon credential) are scanned
/// exactly, patterns by shape. **Fail closed:** any git or I/O error
/// is an `Err` — the caller refuses the push rather than scanning
/// nothing and proceeding.
fn prepush_secret_findings(
    worktree: &Path,
    base_branch: &str,
    touched: &[String],
    inventory: &[String],
) -> Result<Vec<String>, FlowError> {
    let mut labels: Vec<String> = Vec::new();
    let mut push_label = |label: String| {
        if !labels.contains(&label) {
            labels.push(label);
        }
    };
    let range = format!("origin/{base_branch}..HEAD");
    let revs = factory_git::git_workdir(worktree, &["rev-list", "--reverse", &range])?;
    for sha in revs.lines() {
        let sha = sha.trim();
        if sha.is_empty() {
            continue;
        }
        let patch = factory_git::git_workdir(
            worktree,
            &[
                "diff-tree",
                "-p",
                "--root",
                "--no-commit-id",
                "--no-textconv",
                "-r",
                sha,
            ],
        )?;
        if scan_patch_for_secrets(&patch, inventory) {
            let short = &sha[..sha.len().min(8)];
            push_label(format!("secret_in_diff:commit-{short}"));
        }
    }
    for path in touched {
        if scan_file_for_secrets(&worktree.join(path), inventory)? {
            push_label(format!("secret_in_diff:{path}"));
        }
    }
    Ok(labels)
}

/// 15A §5.2 — the PR-confirm fire condition, read off the replay: a
/// `PrOpenConfirmed` whose seq is NEWER than the last `PrCreated`/
/// `PrUpdated`. A confirm consumed by the PR it produced (PrCreated
/// appended after it) makes the condition false forever — the drive
/// never re-fires on an old confirm (idempotent by seq, not by a
/// consumed flag). No confirm at all: false.
fn pr_confirm_pending(events: &[Recorded]) -> bool {
    let newest_pr = events
        .iter()
        .rev()
        .find(|r| {
            matches!(
                r.event,
                TaskEvent::PrCreated { .. } | TaskEvent::PrUpdated { .. }
            )
        })
        .map(|r| r.seq);
    let newest_confirm = events
        .iter()
        .rev()
        .find(|r| matches!(r.event, TaskEvent::PrOpenConfirmed { .. }))
        .map(|r| r.seq);
    match (newest_confirm, newest_pr) {
        (Some(confirm), Some(pr)) => confirm > pr,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// Why the completeness re-check refused a PR-confirm fire (15A §5.2).
/// Every refusal is retry-eligible: nothing is consumed, nothing pushed,
/// a later drive runs the re-check again.
#[derive(Debug)]
enum ConfirmRefusal {
    /// The branch has no commit head at all.
    NoHead,
    /// The worktree carries uncommitted work — the git-provisioning
    /// shape (infra healing), never PR-confirm.
    DirtyTree,
    /// The branch carries no commits ahead of `origin/<base>`.
    NoCommits,
    /// No `.png`/`.svg` asset is committed under `pr-assets/` — the §9
    /// visual the create_pr gate hard-fails without.
    NoVisual,
}

impl ConfirmRefusal {
    fn reason(&self) -> &'static str {
        match self {
            Self::NoHead => "the branch has no commit head",
            Self::DirtyTree => {
                "the worktree is dirty (uncommitted work is infra healing, not PR-confirm)"
            }
            Self::NoCommits => "the branch has no commits ahead of the base branch",
            Self::NoVisual => "no .png/.svg asset is committed under pr-assets/ (§9)",
        }
    }
}

/// The completeness re-check outcome.
#[derive(Debug)]
enum ConfirmCheck {
    /// Complete: head, clean tree, commits ahead of the base, §9 visual.
    Complete {
        head: String,
    },
    Refused(ConfirmRefusal),
}

/// The completeness re-check a PR-confirm must pass before the daemon
/// pushes (15A §5.2) — four READ-ONLY invocations, daemon-side, over the
/// registry paths (never agent-influenced): the branch head exists, the
/// tree is clean, the branch is ahead of `origin/<base>`, and a §9
/// visual is committed. A git FAULT propagates (fail-closed, the same
/// discipline as the pre-push secret scan); a failed CHECK is a named
/// refusal, never an error.
fn confirm_recheck(
    wt: &Path,
    co: &Path,
    base_branch: &str,
    task_id: u64,
) -> Result<ConfirmCheck, FlowError> {
    // 1. branch head exists (an unborn HEAD fails the verify — refusal).
    let head = match factory_git::git_workdir(
        wt,
        &["--no-optional-locks", "rev-parse", "--verify", "HEAD"],
    ) {
        Ok(s) => s.trim().to_string(),
        Err(_) => return Ok(ConfirmCheck::Refused(ConfirmRefusal::NoHead)),
    };
    // 2. clean tree: uncommitted work is the git-provisioning shape —
    //    infra healing, never PR-confirm.
    let status = factory_git::git_workdir(wt, &["--no-optional-locks", "status", "--porcelain"])?;
    if !status.trim().is_empty() {
        return Ok(ConfirmCheck::Refused(ConfirmRefusal::DirtyTree));
    }
    // 3. the branch carries commits ahead of the base (run from the
    //    registry checkout: the task branch lives in the shared common
    //    dir, `origin/<base>` in the checkout's remotes).
    let branch = factory_git::branch_name(task_id);
    let ahead = match factory_git::git_workdir(
        co,
        &[
            "--no-optional-locks",
            "rev-list",
            "--count",
            &format!("origin/{base_branch}..{branch}"),
        ],
    ) {
        Ok(s) => s.trim().parse::<i64>().unwrap_or(0),
        Err(_) => return Ok(ConfirmCheck::Refused(ConfirmRefusal::NoCommits)),
    };
    if ahead < 1 {
        return Ok(ConfirmCheck::Refused(ConfirmRefusal::NoCommits));
    }
    // 4. the §9 visual: a committed .png/.svg under pr-assets/ (the
    //    create_pr gate hard-fails the drive without one — refuse here
    //    instead, retry-eligible).
    let files = factory_git::git_workdir(wt, &["--no-optional-locks", "ls-files", "pr-assets/*"])?;
    let visual = files.lines().any(|line| {
        Path::new(line.trim())
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("png") || ext.eq_ignore_ascii_case("svg"))
    });
    if !visual {
        return Ok(ConfirmCheck::Refused(ConfirmRefusal::NoVisual));
    }
    Ok(ConfirmCheck::Complete { head })
}

/// The synthesized verdict the confirm path pushes in place of the
/// implementer's (15A §5.2): the confirm acts on the branch AS COMMITTED,
/// and the implementer's verdict was never durably stored (the park
/// precedes any run; a crashed drive's verdict died with it), so the PR
/// body's one-line summary and the evidence doc carry the confirmation
/// fact itself — the human act, the task, the head — plus the plan's own
/// title, through the same bounded shapes `summary_line`/
/// `write_record_docs` already render.
fn confirm_verdict(task_id: u64, head: &str, plan: &PlanRow) -> ImplementerVerdict {
    ImplementerVerdict {
        status: "done".to_string(),
        summary: Some(format!(
            "human-confirmed push of the implementer's committed work — task {task_id}, head {head} ({})",
            plan_title(&plan.body)
        )),
        evidence: Some(format!(
            "Human-confirmed PR open (15A §5.2): the daemon pushed the branch's committed work \
             at `{head}` without re-dispatching an agent; the scope, protected-path, secret, and \
             §9 visual gates ran unchanged."
        )),
        risk: Some(
            "Human-confirmed push: the branch content is the implementer's last committed tree; \
             the mechanical gates ran on it verbatim."
                .to_string(),
        ),
        how_to_revert: None,
        visuals: None,
        checks_run: None,
    }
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
        llm_endpoint,
        gh_credential,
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
    factory_git::fetch_ssh(
        &cfg.checkout,
        &cfg.github.ssh_url(),
        cfg.deploy_key_or(ssh_key),
        known_hosts,
    )?;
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
    // Registry-threaded commondir expectation (PR #34 review): daemon
    // git validates this worktree's .git pointer + commondir against
    // cfg.checkout — agent-controlled paths are never ground truth.
    // Covers the pre-existing-worktree restart window that
    // `create_worktree` registration cannot.
    factory_git::register_worktree_common(&worktree, &cfg.checkout);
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
    // 15A §5.2 "Open the missing PR" — the PR-confirm fire: a human
    // confirmed (Discord button / `factory open-pr` records
    // `PrOpenConfirmed`) that this parked row's committed work IS the
    // result. The fire condition is the replay itself: a `PrOpenConfirmed`
    // newer than the last `PrCreated`/`PrUpdated` (the PR consumes the
    // confirm forever — idempotent), the row drivable, and the
    // completeness re-check passing. On fire the agent dispatch (budget/
    // results gates, ImplementationStarted, the run, the verdict, the
    // fixer batch) is SKIPPED and the committed tail below runs
    // unchanged — every gate, the push, the adopt-or-create PR. Never a
    // bypass: a secret-gate hit still parks SecurityFinding as usual.
    let confirm_fire = pr_confirm_pending(&store.replay(task_id)?)
        && matches!(rec.state()?, TaskState::Approved | TaskState::Implementing);
    let mut confirmed_verdict: Option<ImplementerVerdict> = None;
    if confirm_fire {
        match confirm_recheck(&worktree, &cfg.checkout, &cfg.base_branch, task_id)? {
            ConfirmCheck::Refused(refusal) => {
                writeln!(
                    out,
                    "task {task_id}: PR-confirm refused — {}: the branch is not complete; \
                     nothing pushed, nothing consumed, a later drive retries",
                    refusal.reason()
                )?;
                finish_drive(&launched)?;
                return Ok(StepOutcome::Waiting);
            }
            ConfirmCheck::Complete { head } => {
                writeln!(
                    out,
                    "task {task_id}: PR confirmed by a human — head {head}; pushing the \
                     committed work through the unchanged gate tail (no agent dispatch)",
                )?;
                confirmed_verdict = Some(confirm_verdict(task_id, &head, &plan));
            }
        }
    } else if let Some((_, head)) = &recorded_head {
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

    // 2.-4. implementer attempt(s) behind the dispatch budget gate — or,
    // on the PR-confirm path (15A §5.2), NOTHING: the agent dispatch,
    // both spend gates, the verdict, and the fixer batch are skipped and
    // the confirmed branch's synthesized verdict carries into the
    // committed tail below. No gate is weakened: the tail (commit →
    // scope drift → protected paths → secrets → push → adopt-or-create
    // PR) is the same one every drive runs, over the same committed tree.
    let (verdict, visuals) = match confirmed_verdict {
        Some(verdict) => (verdict, Vec::new()),
        None => {
            // P2 evidence gate policy, resolved once: it shapes the
            // implementer prompt (the gate contract is taught ONLY when the
            // gates are enabled) and the post-verdict gate loop below.
            let gate_policy = gates::GatePolicy::of(cfg);
            let base_prompt = read_prompt_file(prompts_dir, "implementer.md")?;
            // P2: the evidence-gate contract (`checks_run` + the refusal
            // budget) rides the prompt ONLY when the gates are enabled — a
            // dark repo's implementer prompt stays byte-identical to the
            // pre-P2 shape (prompt-induced drift is measured, never
            // injected). The contract lives in `gates::IMPLEMENTER_GATE_RULES`,
            // not in the static `prompts/implementer.md`.
            let base_prompt = if gate_policy.enabled {
                format!("{base_prompt}{}", gates::IMPLEMENTER_GATE_RULES)
            } else {
                base_prompt
            };
            // M6 P2 (cybernetic A2): the same repo drift rate the approve voice
            // printed, arriving beside the declared scope at the moment the delta is
            // written. Advisory by construction: an aggregate-read failure removes
            // the sentence, never the drive (the scope gate itself is `plan::scope_drift`
            // downstream and does not consult this number).
            let drift_note = repo_drift(store, &cfg.name)
                .and_then(|(drifted, total)| scope_discipline_note(cfg, drifted, total));
            // P3.10: the staged-skills catalog rides the implementer prompt when
            // the knob dir holds parseable packages; missing/malformed ⇒ no
            // block ⇒ byte-identical prompt.
            let skills_block =
                staged_skills().and_then(|staged| skills_prompt_block(&staged.packages));
            let impl_prompt = implementer_prompt(
                &base_prompt,
                &plan.hash,
                &plan.body,
                &prompt,
                &fix_packet,
                drift_note.as_deref(),
                skills_block.as_deref(),
            );
            let (mut verdict, mut gate_run_id, mut gate_trace) = match run_implementer_attempt(
                store,
                &rec,
                omp,
                cfg,
                prompts_dir,
                llm_endpoint.as_deref(),
                traces_dir,
                task_id,
                &worktree,
                &impl_prompt,
                tier,
                &mut launched,
            )? {
                AttemptOutcome::Escalated => {
                    finish_drive(&launched)?;
                    return Ok(StepOutcome::Escalated);
                }
                AttemptOutcome::Done {
                    verdict,
                    run_id,
                    trace_path,
                } => (verdict, run_id, trace_path),
            };
            // P2 evidence gate (modulation plan §3, policy-gated on
            // `[repos.modulation]`): the `done` verdict is cross-checked
            // against the commands ACTUALLY EXECUTED in the run trace and
            // the diff — never the verdict's self-report (§9.5). A refusal
            // cites the specific missing loci; the budget is ONE per task
            // (the replay-counted `VerdictGateRefused` records), so the
            // first refusal re-dispatches in-drive with the refusal packet
            // and a second gate-failing verdict parks `Escalated` instead
            // of looping the model against the gate. Shadow records the
            // firing (`refused: false`) and the verdict binds; dark never
            // evaluates. The PR-confirm path skips the gate by
            // construction (no agent run, no trace — the human confirmed).
            if gate_policy.enabled && verdict.status == "done" {
                let impl_prefix = format!("factory-task{task_id}-implementer-");
                loop {
                    // An unreadable trace reads as "nothing executed" —
                    // the gate's honest answer for a stream that shows no
                    // verification (write_trace failure already failed the
                    // run, so this is the defensive half only).
                    let trace_text = std::fs::read_to_string(&gate_trace).unwrap_or_default();
                    // Git-failure doctrine: an infra hiccup never refuses —
                    // a failed `touched_paths`/`git_workdir` yields `None`,
                    // and the gate skips its diff-dependent condition 3 (the
                    // trace conditions 1-2 still enforce).
                    let touched = factory_git::touched_paths(&worktree, &cfg.base_branch).ok();
                    let diff = factory_git::git_workdir(
                        &worktree,
                        &["diff", &format!("origin/{}...HEAD", cfg.base_branch)],
                    )
                    .ok();
                    match gates::implementer_evidence_gate(
                        &cfg.checks,
                        &verdict,
                        &trace_text,
                        touched.as_deref(),
                        diff.as_deref(),
                    ) {
                        Ok(()) => break,
                        Err(refusal) => {
                            let spent =
                                gates::refusal_budget_spent(&store.replay(task_id)?, &impl_prefix);
                            let decision = gates::gate_decision(&gate_policy, spent);
                            rec.record_keyed(
                                &format!("verdict_gate:{gate_run_id}"),
                                TaskEvent::VerdictGateRefused {
                                    run_id: gate_run_id.clone(),
                                    gate: refusal.gate.to_string(),
                                    reason: refusal.reason.clone(),
                                    refused: decision.refused,
                                },
                            )?;
                            if decision.refused {
                                writeln!(
                                    out,
                                    "task {task_id}: evidence gate refused the implementer \
                                     verdict ({}) — one re-dispatch carrying the refusal message",
                                    refusal.gate
                                )?;
                                let refusal_prompt = format!(
                                    "{impl_prompt}\n\n## Evidence-gate refusal — fix exactly \
                                     these\n\n{}\n",
                                    refusal.reason
                                );
                                match run_implementer_attempt(
                                    store,
                                    &rec,
                                    omp,
                                    cfg,
                                    prompts_dir,
                                    llm_endpoint.as_deref(),
                                    traces_dir,
                                    task_id,
                                    &worktree,
                                    &refusal_prompt,
                                    tier,
                                    &mut launched,
                                )? {
                                    AttemptOutcome::Escalated => {
                                        finish_drive(&launched)?;
                                        return Ok(StepOutcome::Escalated);
                                    }
                                    AttemptOutcome::Done {
                                        verdict: v2,
                                        run_id: r2,
                                        trace_path: t2,
                                    } => {
                                        verdict = v2;
                                        gate_run_id = r2;
                                        gate_trace = t2;
                                    }
                                }
                            } else if !gate_policy.shadow {
                                // Live, budget spent: the re-dispatch
                                // produced a second gate-failing verdict —
                                // park for a human instead of refusing
                                // again (the budget-gate precedent, 12A
                                // §10). The refusal message rides the
                                // packet: it names the missing loci.
                                let events = store.replay(task_id)?;
                                rec.record_keyed(
                                    &format!("escalated:{task_id}:gate:{gate_run_id}"),
                                    TaskEvent::Escalated {
                                        reason: EscalationReason::VerdictGate,
                                    },
                                )?;
                                store.write_escalation(
                                    task_id,
                                    "verdict_gate",
                                    &crate::worker::escalation_summary(
                                        EscalationReason::VerdictGate,
                                        &[refusal.reason],
                                        &events,
                                    ),
                                )?;
                                writeln!(
                                    out,
                                    "task {task_id}: evidence gate refused twice — parked \
                                     Escalated (the refusal budget is one per task)"
                                )?;
                                finish_drive(&launched)?;
                                return Ok(StepOutcome::Escalated);
                            } else {
                                // Shadow: recorded, the verdict binds.
                                writeln!(
                                    out,
                                    "task {task_id}: evidence gate fired (shadow — recorded, \
                                     verdict binds)"
                                )?;
                                break;
                            }
                        }
                    }
                }
            }
            // Visual-evidence claims, validated against the worktree right here
            // (the claim is never trusted): mermaid passes through as fenced
            // markdown, images must exist under the task's record-doc images dir.
            // Invalid claims drop with a warning — visuals never gate the drive.
            // Collected AFTER the evidence gate so the visuals are the
            // binding verdict's (a refused verdict's claims never render).
            let visuals = collect_visuals(
                &worktree,
                task_id,
                &cfg.github.owner,
                &cfg.github.repo,
                verdict.visuals.as_deref().unwrap_or_default(),
                out,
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
                        let fix_prompt = format!(
                            "{impl_prompt}\n\n## Check failures — fix exactly these\n\n{report}\n"
                        );
                        match run_implementer_attempt(
                            store,
                            &rec,
                            omp,
                            cfg,
                            prompts_dir,
                            llm_endpoint.as_deref(),
                            traces_dir,
                            task_id,
                            &worktree,
                            &fix_prompt,
                            tier,
                            &mut launched,
                        )? {
                            AttemptOutcome::Escalated => {
                                finish_drive(&launched)?;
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
                        finish_drive(&launched)?;
                        return Ok(StepOutcome::Escalated);
                    }
                }
            }
            // The boxed verdict moves out: downstream (record docs,
            // summary line, PR body) takes the plain verdict exactly as
            // the PR-confirm arm produces it.
            (*verdict, visuals)
        }
    };

    // 5. Commit first: scope drift is a committed-tree question
    // (touched_paths diffs `origin/<base>...HEAD`), so the drift gate runs
    // post-commit and only the push waits on it.
    // 5.1 The record docs (approved plan + implementation evidence) ride
    // the commit: the PR body links to them instead of carrying them.
    write_record_docs(&worktree, task_id, &plan, tier, &verdict, &visuals)?;
    let short_title = plan_title(&plan.body);
    factory_git::commit_all(
        &worktree,
        &format!("factory(task-{task_id}): impl — {short_title}"),
    )?;
    let touched = factory_git::touched_paths(&worktree, &cfg.base_branch)?;
    // The record docs are factory metadata, never scope drift: the
    // `docs/factory/**` prefix is exempt by construction — a constant,
    // never planner-declared (an agent cannot widen its own scope).
    let mut scope = plan.scope_paths.clone();
    scope.push(factory_github::RECORD_DOCS_SCOPE.to_string());
    let drift = scope_drift(&scope, &touched);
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
        // 8A §4 emphasis, mechanical: drift that lands ON registry-protected
        // paths is a Tier3 delta — a protected file is hard to reverse by
        // definition, so the version that authorizes it may not ride the
        // plan's original tier. The same intersecting paths become the delta
        // version's `protected_path_decls`: approving the extension also
        // declares exactly those protected touches for the gate re-run the
        // next drive performs (11A §3 — the decls always live in the row,
        // never in the worktree). Empty-decl drift versions keep the plan's
        // tier and declare nothing.
        let drift_protected =
            factory_verify::undeclared_protected(&drift, &cfg.protected_paths, &[]);
        let delta_tier = if drift_protected.is_empty() {
            tier
        } else {
            tier.max(RiskTier::Tier3)
        };
        // Decls are CUMULATIVE: the delta row carries everything the human
        // already approved PLUS the new drift∩protected paths. The gate
        // judges against the union of approved rows (below) either way, but
        // a self-describing approved row keeps "approving v N authorizes
        // exactly these files" true per version (M4-review defect 1).
        let prior_decls = store.approved_protected_decls(task_id)?;
        let decls = {
            // Deterministic order: prior approved order first, then the
            // new drift∩protected PATHS, then the registry PATTERNS they
            // hit (finding 6: the CI judge reads pattern text, so the
            // approved row that authorizes a protected touch declares the
            // pattern in the judge's own language, not only the path).
            let mut ordered = prior_decls;
            for d in drift_protected.iter().chain(
                factory_verify::matched_protected_patterns(&drift_protected, &cfg.protected_paths)
                    .iter(),
            ) {
                if !ordered.iter().any(|x| x == d) {
                    ordered.push(d.clone());
                }
            }
            ordered
        };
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
            _ => store.insert_plan_version(
                task_id,
                &hash,
                &body,
                delta_tier,
                &scope,
                &acceptance,
                &decls,
            )?,
        };
        rec.record_keyed(
            &format!("plan_generated:{task_id}:{version}"),
            TaskEvent::PlanGenerated {
                plan_version_id: version,
                hash,
                tier: delta_tier,
            },
        )?;
        writeln!(
            out,
            "task {task_id}: extended plan v{version} ({delta_tier:?}) awaiting `factory approve` — daemon continues on approval"
        )?;
        finish_drive(&launched)?;
        return Ok(StepOutcome::AwaitingPlanApproval);
    }

    // 5.5. Pre-PR protected-path gate (docs/specs/11A §3, 8A §4): touched
    // paths that hit a registry `protected_paths` pattern but NO pattern the
    // APPROVED plan versions declared. The decls come from the UNION of the
    // `approvals`-joined `plan_versions` rows — the approved words of EVERY
    // version the human signed, never the newest row alone (M4-review
    // defect 1: newest-only judging oscillates {A,B} forever), never
    // anything inside the worktree — so the implementation cannot relax its
    // own judge. Non-empty ⇒ the approval binding is revoked for the delta:
    // the task re-parks for plan approval BEFORE any push, so no PR exists
    // for an undeclared protected touch. The drift gate parked first, so
    // everything reaching here is in scope; this gate asks the second
    // question — was the in-scope protected file DECLARED?
    let decls = store.approved_protected_decls(task_id)?;
    let undeclared = factory_verify::undeclared_protected(&touched, &cfg.protected_paths, &decls);
    if !undeclared.is_empty() {
        rec.record_keyed(
            &format!("protected:{task_id}:{}", hash_body(&undeclared.join("\n"))),
            TaskEvent::ProtectedPathsUndeclared {
                paths: undeclared.clone(),
            },
        )?;
        writeln!(
            out,
            "task {task_id}: protected paths touched without a declaration in the approved plan:"
        )?;
        for p in &undeclared {
            writeln!(out, "  {p}")?;
        }
        // The delta version: approved body verbatim + the "Protected paths
        // touched" section (Tier3 forced-rollback note included, 8A §4);
        // scope UNCHANGED (drift already parks any out-of-scope touch);
        // decls = prior approved decls ∪ the intersecting paths, so this
        // row is SELF-CONTAINED — approving it authorizes every protected
        // touch of the tree, and the gate re-run passes on the same tree
        // even when an earlier decl lived in a superseded row.
        // The CI patterns the undeclared touches hit: the delta declares
        // BOTH languages — the exact paths (what the daemon gate re-runs
        // match by the pattern matcher) and the registry patterns (what
        // the CI judge demands after its marker, finding 6).
        let undeclared_patterns =
            factory_verify::matched_protected_patterns(&undeclared, &cfg.protected_paths);
        let delta_decls = {
            let mut ordered = decls.clone();
            for p in undeclared.iter().chain(undeclared_patterns.iter()) {
                if !ordered.iter().any(|x| x == p) {
                    ordered.push(p.clone());
                }
            }
            ordered
        };
        let body = extend_plan_md_protected(&plan.body, &undeclared, &undeclared_patterns);
        let hash = hash_body(&body);
        let delta_tier = tier.max(RiskTier::Tier3);
        let acceptance = parse_acceptance_criteria(&body);
        let version = match store.latest_unapproved_plan(task_id)? {
            Some(pending) if pending.hash == hash => pending.id,
            _ => store.insert_plan_version(
                task_id,
                &hash,
                &body,
                delta_tier,
                &plan.scope_paths,
                &acceptance,
                &delta_decls,
            )?,
        };
        rec.record_keyed(
            &format!("plan_generated:{task_id}:{version}"),
            TaskEvent::PlanGenerated {
                plan_version_id: version,
                hash,
                tier: delta_tier,
            },
        )?;
        writeln!(
            out,
            "task {task_id}: extended plan v{version} ({delta_tier:?}, NO push) awaiting `factory approve`"
        )?;
        finish_drive(&launched)?;
        return Ok(StepOutcome::AwaitingPlanApproval);
    }

    // 5.6. Pre-push secret gate (2026-12-11 audit): the review-side
    // `secret_in_diff` triggers only fire AFTER the branch is pushed,
    // by which time a committed credential is already published on
    // GitHub (closing the PR does not unpublish the branch). Scan
    // before step 6: any hit raises the same security escalation the
    // review consolidation raises, parks the task Escalated, and
    // refuses the push. Labels only — matched secret text is never
    // printed, logged, or stored by this gate.
    let head_before_push = factory_git::head_sha(&worktree)?;
    let mut inventory_values: Vec<String> = omp
        .traces_redactions
        .iter()
        .map(|(_, v)| v.clone())
        .collect();
    if !gh_credential.is_empty() {
        inventory_values.push(gh_credential.clone());
    }
    // `?` is the fail-closed half: a scan error (git or I/O) aborts the
    // drive before any push instead of scanning nothing and pushing.
    let secret_labels =
        prepush_secret_findings(&worktree, &cfg.base_branch, &touched, &inventory_values)?;
    if !secret_labels.is_empty() {
        for label in &secret_labels {
            store.raise_security_escalation(task_id, &head_before_push, label, None)?;
        }
        // One aggregated packet after the loop, not per label (14A v2.1).
        store.notify_security_scan(task_id, &head_before_push)?;
        rec.record_keyed(
            &format!("m3:sec:{task_id}:{head_before_push}"),
            TaskEvent::Escalated {
                reason: EscalationReason::SecurityFinding,
            },
        )?;
        writeln!(
            out,
            "task {task_id}: {} pre-push secret finding(s) at {head_before_push} — push refused, escalated for human ack",
            secret_labels.len()
        )?;
        finish_drive(&launched)?;
        return Ok(StepOutcome::Escalated);
    }

    // 5.7. Criterion evidence record (8A §3): the plan's bound criterion
    // checks execute against the committed tree — after every gate that
    // could still park the task (drift/protected/secret), so rows only
    // ever exist for heads that actually ship — and immediately before
    // the push, with head = head_before_push (the exact SHA the push
    // carries). FAILING CHECKS CHANGE NOTHING: no state transition, no
    // fix-batch feeding, no push refusal — instrument, not gate (8A §4
    // M6 P2 precedent); reviewers and `factory status` consume the
    // record, and `merge_ready` does not in this slice.
    let criterion_checks = parse_criterion_checks(&plan.body);
    if !criterion_checks.is_empty() {
        run_criterion_checks(
            cfg,
            task_id,
            &worktree,
            &head_before_push,
            &criterion_checks,
            &parse_acceptance_criteria(&plan.body),
            store,
            &mut launched,
            out,
        )?;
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
        cfg.deploy_key_or(ssh_key),
        known_hosts,
        &branch,
    )?;
    let title = format!("factory(task-{task_id}): {short_title}");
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
            finish_drive(&launched)?;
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
        None => {
            // DiscordMod AGENT.MD §9 (plan item 5): the implementer captures or
            // generates a meaningful visual of the observable result per task
            // (rendered CLI or gate output, before/after, or an SVG diagram —
            // the runner image has no SVG-to-PNG rasterizer), and the pipeline
            // is generic over the asset bytes. §9 is absolute: no asset, no PR
            // — the drive fails with `FlowError::PrImage` and rides the bounded
            // infra-fault surface.
            let asset = pr_image_asset(&worktree)?.ok_or_else(|| {
                FlowError::PrImage(format!(
                    "task {task_id}: no .png/.svg asset under pr-assets/ on the branch — \
                     §9 requires the implementer to commit a visual of the observable result"
                ))
            })?;
            // Gist token ladder (env override, else the mcp.json compose.yaml
            // mounts path-identically): the token rides only inside the octocrab
            // client's memory for this POST — never an out line, event, store
            // row, or error string, never .git/config (the push above already
            // went out over the SSH deploy key; the push path is unchanged).
            let raw_url = host_pr_image(&OctoGist::new(resolve_gist_token()?), &asset)?;
            // Resolution A (2026-12-10): the gist embed rides as the FIRST
            // visual — the human-first body renders it in the Visual evidence
            // section, above the checklist. The old trailing `## Screenshots`
            // section and its blob-view fallback link are gone; the blob view
            // stays reachable from the PR's own commits.
            let mut visuals = visuals;
            visuals.insert(
                0,
                PrVisual::Image {
                    url: raw_url,
                    caption: Some("the observable result (§9)".to_string()),
                },
            );
            gh.create_pr(
                &cfg.github.owner,
                &cfg.github.repo,
                &title,
                &branch,
                &cfg.base_branch,
                &pr_body(
                    &short_title,
                    // The body's one-line summary: the implementer's verdict
                    // summary, collapsed + hard-bound — the human opener is
                    // one or two sentences, never a paragraph.
                    &summary_line(&verdict),
                    &factory_github::task_doc_links(
                        &cfg.github.owner,
                        &cfg.github.repo,
                        &branch,
                        task_id,
                    ),
                    &plan.hash,
                    // The CI declaration payload (finding 6): the approved
                    // decls UNION the registry patterns this diff actually
                    // hits. The judge demands every matched pattern after its
                    // marker; a planner declaring the path `deploy/x.sh` would
                    // otherwise pass the daemon gate (pattern matcher covers
                    // it) yet fail the independent re-check (pattern text
                    // missing). Unioning here keeps both judges speaking to the
                    // same facts, from the daemon's view of the diff.
                    &{
                        let mut declared = decls.clone();
                        for pat in factory_verify::matched_protected_patterns(
                            &touched,
                            &cfg.protected_paths,
                        ) {
                            if !declared.iter().any(|d| d == &pat) {
                                declared.push(pat);
                            }
                        }
                        declared
                    },
                    // The pre-merge checklist is THIS repo's gate list
                    // (round-2 item 10), never another repo's prose.
                    &cfg.pr_checklist(),
                    &visuals,
                ),
            )?
        }
    };
    // M4-review finding 14: the catch-all merge observer may have landed a
    // human's head push THROUGH THIS DRIVE (`PrUpdated` is the legal
    // `Implementing -> PrOpen` edge). The PR then exists and its head is
    // already recorded under the watch's key, and appending `PrCreated`
    // would fail as an invalid transition, aborting the drive before
    // `finish_drive` hygiene (failed drive + late token revoke per push).
    // The push above is done and GitHub has the PR — treat it as
    // adopted-PR success; the watch owns the row from here.
    if pr_created_is_superseded(rec.state()?) {
        store.set_pr_url(
            task_id,
            &format!(
                "https://github.com/{}/{}/pull/{}",
                cfg.github.owner, cfg.github.repo, pr.number
            ),
        )?;
        writeln!(
            out,
            "task {task_id}: PR #{n} head already observed by the merge watch mid-drive \
             (row in {state:?}); push adopted, no PrCreated append",
            n = pr.number,
            state = rec.state()?
        )?;
        finish_drive(&launched)?;
        return Ok(StepOutcome::PrCreated);
    }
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
    finish_drive(&launched)?;
    Ok(StepOutcome::PrCreated)
}

/// One implementer attempt behind the dispatch budget gate: attempt
/// numbering comes from durable run rows (identity across restarts), the
/// run row opens BEFORE the container launches so an interrupted attempt is
/// recoverable rather than invisible, and every finish closes the row with
/// its accounting — including a bad verdict, which genuinely FAILS the run
/// (12A §4: exited-0-but-unparseable is `Failed`, kind `Agent`).
enum AttemptOutcome {
    /// The run completed and its verdict parsed. `run_id` + `trace_path`
    /// ride along for the P2 evidence gate: the gate reads the run trace
    /// (the commands actually executed), never the verdict's self-report.
    /// The verdict is boxed to keep the variant sizes close (the
    /// `large_enum_variant` lint — `Escalated` is a unit).
    Done {
        verdict: Box<ImplementerVerdict>,
        run_id: String,
        trace_path: String,
    },
    /// A gate refused the dispatch: `BudgetExhausted` (dormant raw caps,
    /// see [`escalate_budget`]) or the results gate `Escalated {
    /// ResultsGate }` (see [`escalate_results_gate`]) recorded with its
    /// summary row; nothing launched.
    Escalated,
}

/// P1 modulation (shadow): resolve the behavioral-policy profile for
/// `(role, model)` and record the resolution as a `ModulationResolved`
/// observation event. The resolved block is returned for the caller to
/// inject — but P1 injects nothing (shadow-only; the P2+ `shadow = false`
/// flip is the owner's deliberate live decision), so callers ignore the
/// return value. Dark by default: no `[repos.modulation]` table,
/// `enabled = false`, or no profile matching `(role, model)` resolves
/// nothing and records nothing, so the launch is byte-identical.
///
/// Failure policy: a load/resolve failure (a broken or unpinned profile
/// tree) skips the recording — P1 modulation is advisory shadow telemetry,
/// never a launch requirement (the `drift_note` precedent: an advisory read
/// failure removes the note, never the drive). A RECORD failure is
/// different: the event is a state no-op by construction, so a rejection
/// means a wiring bug — that propagates, never swallowed.
fn resolve_modulation(
    cfg: &RepoConfig,
    role: &str,
    run_id: &str,
    rec: &Recorder,
) -> Result<Option<String>, FlowError> {
    let Some(mod_cfg) = cfg.modulation.as_ref() else {
        return Ok(None); // dark: no table
    };
    if !mod_cfg.enabled {
        return Ok(None); // dark: table present but not enabled
    }
    // profile_dir: relative resolves against the repo checkout (the daemon
    // sees both at the same path); absolute is taken as-is.
    let profile_dir = if mod_cfg.profile_dir.is_absolute() {
        mod_cfg.profile_dir.clone()
    } else {
        cfg.checkout.join(&mod_cfg.profile_dir)
    };
    // Load + resolve + render: best-effort (advisory shadow telemetry). A
    // broken/unpinned tree skips the recording, never blocks the launch.
    let Ok(profiles) = factory_modulation::load(&profile_dir) else {
        return Ok(None);
    };
    // The effective primary: the head of the registry model chain, or None
    // for an unpinned host-default role.
    let chain = cfg.model_chain_for_role(role);
    let primary = chain.first().map(String::as_str);
    let Some(profile) = factory_modulation::resolve(&profiles, role, primary) else {
        return Ok(None); // no profile matches (role, model)
    };
    let block = factory_modulation::render(profile, role, None);
    // Record the resolution. `injected: false` — P1 shadow records what
    // WOULD inject, never injects. A record rejection is a wiring bug (the
    // event is a state no-op by construction): propagate, never swallow.
    let key = format!("modulation:{run_id}");
    rec.record_keyed(
        &key,
        TaskEvent::ModulationResolved {
            run_id: run_id.to_string(),
            profile_id: profile.profile_id.clone(),
            sections: block.included.clone(),
            estimated_tokens: block.estimated_tokens,
            injected: false,
        },
    )?;
    Ok(Some(block.text))
}

// Fixed-sequence private helper: every argument is a distinct dependency
// one attempt needs; bundling them would only rename the plumbing.
#[allow(clippy::too_many_arguments)]
fn run_implementer_attempt(
    store: &Store,
    rec: &Recorder,
    omp: &mut OmpAdapter,
    cfg: &RepoConfig,
    prompts_dir: &Path,
    llm_endpoint: Option<&str>,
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
    // Results-based spend gate (12A §10) — the LIVE spend enforcement
    // beside the dormant raw caps above: once cumulative spend crosses
    // the tier's large-spend token threshold, the next dispatch requires
    // a RESULT (an open PR) — the talk's prescription ("require results
    // for large spend rather than cap") — and parks Escalated{ResultsGate}
    // without one. Pre-dispatch by construction: a refused dispatch
    // leaves no run row. NOT wired at the reviewer dispatch (review.rs):
    // that gate takes its head sha from `latest_head` — PR existence is
    // its precondition, so the gate would be structurally a no-op there.
    if spend_gate(store, task_id, tier)?.is_some() {
        escalate_results_gate(store, task_id, tier, &run_id)?;
        return Ok(AttemptOutcome::Escalated);
    }
    // P1 modulation (shadow): resolve the policy profile for this run and
    // record it. After the dispatch gates (a gated run records nothing),
    // before start_run (a hard failure leaves no run row). Injects nothing
    // — P1 is shadow-only. The `?` propagates a RECORD rejection (a wiring
    // bug: the event is a state no-op by construction, so rejection means
    // the no-op arm or the state matrix is wrong); load/resolve failures
    // are already best-effort `Ok(None)` inside the helper. The resolved
    // block is deliberately unused in P1 (no injection path yet).
    let _resolved_block = resolve_modulation(cfg, "implementer", &run_id, rec)?;
    store.start_run(task_id, &run_id, attempt, "implementer")?;
    rec.record_keyed(
        &format!("impl:{run_id}"),
        TaskEvent::ImplementationStarted {
            run_id: run_id.clone(),
        },
    )?;
    let mut launch = implementer_launch(
        cfg,
        llm_endpoint,
        traces_dir,
        task_id,
        worktree,
        attempt as u32,
    )?;
    // Progressive tool disclosure (gap 7): stage the pinned overlay +
    // block for this attempt (every attempt re-stages into the same
    // scratch; the write is idempotent). Catalog missing = None =
    // baseline launch, byte-identical.
    launch.tool_disclosure = stage_tool_disclosure(prompts_dir, traces_dir, task_id);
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
            // Budget exhaustion fires ONLY before a launch. Every dispatch
            // point re-reads the caps at its own gate: this function's
            // pre-dispatch check above (the fixer batch and next tick's
            // attempt both re-enter through it), and the review dispatch
            // (`review.rs`, pre-round gate). The post-run check that used
            // to sit here escalated BEFORE the drive reached its push+PR
            // step, stranding the committed work in an `Implementing` row
            // that resume could never move — observed live on the M5 exit
            // run (task 10: commit sat unpushed; with the consumed static
            // dedup key the repeated escalation was even silent). Push and
            // PR creation launch no agent, so this attempt finishes its
            // bookkeeping; the next launch pays the gate.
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
            // The run id + trace path ride for the P2 evidence gate (the
            // gate reads the trace's executed commands, never the
            // verdict's self-report).
            Ok(AttemptOutcome::Done {
                verdict: Box::new(verdict),
                run_id,
                trace_path: trace.to_string(),
            })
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

/// The first exhausted budget for the task's tier — DISABLED (owner
/// directive 2026-12-09): hard budget caps are removed; usage is tracked as
/// a metric only (agent_runs rows, the `factory status` overhead lines, the
/// laya export). Both dispatch gates (implementer, reviewer) call this, so
/// both now launch unconditionally. The machinery stays wired and dormant —
/// `default_budgets`, `escalate_budget`, the `BudgetExhausted` event and its
/// state arms — so enforcement returns by deleting this early return.
/// Why: task 23 — a 14.97M-token cold-cache implementer run tripped the 10M
/// Tier2 `tokens` cap and parked a done task (CI green, PR open) behind the
/// review gate. The caps remain the source of the gh-token TTL
/// (`wall_clock_secs` in the launch plumbing) and the numbers to restore.
/// The live spend enforcement is the results gate beside it
/// ([`spend_gate`]): large spend REQUIRES a result rather than stopping.
pub(crate) fn budget_exhausted(
    _store: &Store,
    _task_id: u64,
    _tier: RiskTier,
) -> Result<Option<&'static str>, FlowError> {
    Ok(None)
}

/// The results-based spend gate (12A §10, gap P1.2) — the LIVE spend
/// enforcement beside the dormant raw caps: `Some("spend_without_results")`
/// iff the task's cumulative `usage().tokens` reached the tier's large-spend
/// threshold ([`factory_core::budget::large_spend_tokens`] — the tier's own
/// token cap, one source) AND no PR is open (`latest_head` is `None`).
/// "Result" = PR existence, deliberately NOT merge-ready: red-CI fix
/// batches are by definition not merge-ready, and a merge_ready predicate
/// would park the fix loop — the wrong target. Pre-dispatch only: it gates
/// the NEXT launch, never an in-flight run (a single-run blowout — the
/// task-23 shape — stays the per-run instruments' job). Planner tokens
/// count: `planner_once` books them (since 7b0fc69), and `usage` sums every
/// role.
pub(crate) fn spend_gate(
    store: &Store,
    task_id: u64,
    tier: RiskTier,
) -> Result<Option<&'static str>, FlowError> {
    let usage = store.usage(task_id)?;
    if usage.tokens < factory_core::budget::large_spend_tokens(tier) {
        return Ok(None);
    }
    if store.latest_head(task_id)?.is_some() {
        return Ok(None); // result exists
    }
    Ok(Some("spend_without_results"))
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
    // Replay first: the tail seq is the resume epoch this escalation must
    // ride (round-2 item 4, same fix the infra-fault keys got). The bare
    // `budget:{task}:{name}` key was consumed ONCE by the first
    // escalation — after `factory escalate` resumed the task and the
    // usage (cumulative across runs) still exceeded the cap, every later
    // escalation collided silently: no event, no state change, no launch,
    // and the task spun in `Implementing` forever (observed live on the
    // M5 exit run, task 10). Keyed on the tail, each post-resume
    // exhaustion appends fresh; a crashed tick re-run still collides.
    let events = store.replay(task_id)?;
    let tail = crate::worker::replay_tail_seq(&events);
    match store.project(task_id)?.state {
        TaskState::Implementing | TaskState::ChecksAndReview => {
            store.record(
                task_id,
                &TaskEvent::BudgetExhausted {
                    budget: name.to_string(),
                },
                &format!("budget:{task_id}:{name}:{tail}"),
            )?;
        }
        _ => {
            // Round-1 finding 11: this arm carried the SAME collision the
            // arm above fixed — `{usage.agent_invocations}` does not move
            // across a resume (usage is cumulative, invocations unchanged
            // when the cap is still exceeded at the same count), so the
            // re-escalation after `factory escalate` appended NOTHING
            // while `write_escalation` still fired a fresh packet EVERY
            // tick. Tail-keyed like its sibling: post-resume escalations
            // append fresh, crashed-tick re-runs still collide.
            store.record(
                task_id,
                &TaskEvent::AgentRunFailed {
                    run_id: planned_run_id.to_string(),
                    kind: FailureKind::BudgetExhaustion,
                },
                &format!("escalated:{task_id}:budget_cap:{tail}"),
            )?;
        }
    }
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

/// Record the results-gate escalation + its decision packet (12A §10).
/// `Escalated { ResultsGate }` is legal from every dispatch state
/// (Approved/Implementing/ChecksAndReview — state.rs's park arm), so one
/// event parks from wherever the gate fired; no `AgentRunFailed` routing
/// like [`escalate_budget`]'s Approved arm. Dedup key rides the replay
/// tail (`results_gate:{task}:{tail}`, the M5 task-10 lesson): post-resume
/// re-escalation appends fresh, a crashed-tick re-run still collides.
/// `planned_run_id` names the launch the gate just refused.
pub(crate) fn escalate_results_gate(
    store: &Store,
    task_id: u64,
    tier: RiskTier,
    planned_run_id: &str,
) -> Result<(), FlowError> {
    let usage = store.usage(task_id)?;
    let threshold = factory_core::budget::large_spend_tokens(tier);
    let events = store.replay(task_id)?;
    let tail = crate::worker::replay_tail_seq(&events);
    store.record(
        task_id,
        &TaskEvent::Escalated {
            reason: EscalationReason::ResultsGate,
        },
        &format!("results_gate:{task_id}:{tail}"),
    )?;
    let summary = crate::worker::escalation_summary(
        EscalationReason::ResultsGate,
        &[format!(
            "tokens {} ≥ {threshold} with no PR open — a result is required before further spend (refused launch: {planned_run_id})",
            usage.tokens
        )],
        &events,
    );
    store.write_escalation(task_id, "results_gate", &summary)?;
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
/// after the heading (M1's rule, byte-identical). The legacy-title fallback.
fn approved_first_summary_line(body: &str) -> String {
    body.lines()
        .find(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .unwrap_or("")
        .to_string()
}

/// The longest title a factory PR carries, in chars: one clear sentence,
/// never a paragraph (plans/pr-humanization-plan-2026-12-10.md).
const TITLE_MAX_CHARS: usize = 72;

/// The longest one-line body summary, in chars — the implementer's verdict
/// summary collapsed and hard-bound (the full text lives in the committed
/// evidence doc).
const SUMMARY_LINE_MAX_CHARS: usize = 240;

/// One line of title text: whitespace and newlines collapsed, leading
/// heading/bullet/quote markers stripped (a chatty planner may paste a
/// markdown heading into `title`).
fn normalize_title(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_start_matches(['#', '>', '-', '*', ' '])
        .trim()
        .to_string()
}

/// Hard bound: cut past the cap at the last space (never mid-word) and
/// mark the cut with an ellipsis.
fn truncate_at(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut cut: String = s.chars().take(max_chars - 1).collect();
    if let Some(sp) = cut.rfind(' ') {
        cut.truncate(sp);
    }
    format!("{cut}…")
}

/// The title bound into a plan body at assembly: the planner's `title`
/// field when present and non-empty, else the summary's first prose line.
/// Normalized + truncated — every plan gets a one-line title, never a
/// paragraph.
fn plan_title_from_summary(summary: &str, verdict_title: Option<&str>) -> String {
    if let Some(t) = verdict_title.map(normalize_title).filter(|t| !t.is_empty()) {
        return truncate_at(&t, TITLE_MAX_CHARS);
    }
    truncate_at(
        &normalize_title(&approved_first_summary_line(summary)),
        TITLE_MAX_CHARS,
    )
}

/// The PR/commit title read back out of an approved plan body: the
/// `# {title}` heading `assemble_plan_md` binds. Legacy bodies (the old
/// `# Plan` heading) fall back to the first prose line, truncated — every
/// stored plan gets a one-line title.
fn plan_title(body: &str) -> String {
    if let Some(line) = body.lines().find(|l| l.starts_with("# ")) {
        let t = normalize_title(&line[2..]);
        if !t.is_empty() && t != "Plan" {
            return truncate_at(&t, TITLE_MAX_CHARS);
        }
    }
    truncate_at(
        &normalize_title(&approved_first_summary_line(body)),
        TITLE_MAX_CHARS,
    )
}

/// The PR body's one-line summary: the implementer's `summary` verdict
/// field (what was actually built), collapsed to one line and hard-bound.
/// Empty stays empty — the title alone carries the body then.
fn summary_line(verdict: &ImplementerVerdict) -> String {
    let raw = verdict.summary.as_deref().unwrap_or("").trim();
    if raw.is_empty() {
        return String::new();
    }
    truncate_at(&normalize_title(raw), SUMMARY_LINE_MAX_CHARS)
}

/// The record docs written into the worktree before `commit_all` so they
/// ride the task commit: the approved plan VERBATIM (`plan.md`) and the
/// implementation evidence (`evidence.md`). They are the durable record
/// the PR body links to instead of carrying — agents and humans both read
/// them from the repo, and they survive the merge.
fn write_record_docs(
    worktree: &Path,
    task_id: u64,
    plan: &PlanRow,
    tier: RiskTier,
    verdict: &ImplementerVerdict,
    visuals: &[PrVisual],
) -> Result<(), FlowError> {
    let dir = worktree.join(factory_github::task_docs_dir(task_id));
    std::fs::create_dir_all(&dir)?;
    let plan_md = format!(
        "<!-- factory task {task_id} · plan-hash {} · tier {tier:?} -->\n\n{}\n",
        plan.hash, plan.body
    );
    std::fs::write(dir.join("plan.md"), plan_md)?;
    let mut evidence_md = format!(
        "<!-- factory task {task_id} · plan-hash {} -->\n\n\
         # Implementation evidence\n\n\
         ## Evidence\n\n{}\n\n\
         ## Risk\n\n{}\n\n\
         ## How to revert\n\n{}\n",
        plan.hash,
        verdict
            .evidence
            .as_deref()
            .unwrap_or("(no evidence reported)"),
        verdict.risk.as_deref().unwrap_or("unspecified"),
        verdict
            .how_to_revert
            .as_deref()
            .unwrap_or("git revert the task commit"),
    );
    if !visuals.is_empty() {
        evidence_md.push_str("\n## Visual evidence\n\n");
        evidence_md.push_str(&render_visuals(visuals));
    }
    std::fs::write(dir.join("evidence.md"), evidence_md)?;
    Ok(())
}

/// The implementer's visual claims, validated against the worktree: an
/// image MUST exist under the task's record-doc images directory (the
/// claim is never trusted), mermaid source passes through as fenced
/// markdown. Invalid claims are dropped with a warning on `out` — visuals
/// decorate the PR, they never gate it.
fn collect_visuals(
    worktree: &Path,
    task_id: u64,
    owner: &str,
    repo: &str,
    claims: &[VisualEvidence],
    out: &mut dyn Write,
) -> Vec<PrVisual> {
    let branch = factory_git::branch_name(task_id);
    let images_prefix = format!("{}/images/", factory_github::task_docs_dir(task_id));
    let mut visuals = Vec::new();
    for c in claims {
        match c.kind.trim() {
            "mermaid" => match c.source.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(src) => visuals.push(PrVisual::Mermaid {
                    source: src.to_string(),
                }),
                None => {
                    let _ = writeln!(
                        out,
                        "task {task_id}: dropping visual — mermaid claim has no source"
                    );
                }
            },
            "image" => {
                let Some(rel) = c.path.as_deref().map(str::trim).filter(|p| !p.is_empty()) else {
                    let _ = writeln!(
                        out,
                        "task {task_id}: dropping visual — image claim has no path"
                    );
                    continue;
                };
                let inside = rel.starts_with(&images_prefix);
                if !inside || !worktree.join(rel).is_file() {
                    let _ = writeln!(
                        out,
                        "task {task_id}: dropping visual — image `{rel}` is outside the task images dir or absent from the worktree"
                    );
                    continue;
                }
                visuals.push(PrVisual::Image {
                    url: factory_github::task_raw_url(owner, repo, &branch, rel),
                    caption: c.caption.clone(),
                });
            }
            other => {
                let _ = writeln!(
                    out,
                    "task {task_id}: dropping visual — unknown kind `{other}`"
                );
            }
        }
    }
    visuals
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

/// The bound criterion checks of an assembled/extended plan body (8A §3):
/// the line-based twin of [`parse_acceptance_criteria`] — inside the
/// `## Criterion checks` section, a `- ` line opens an entry (the
/// criterion text) and a following `  check: ` line carries the command.
/// A body without the section (or with zero valid entries) returns empty;
/// the new `## ` heading terminates the criteria section, so
/// [`parse_acceptance_criteria`] is unaffected either way.
pub(crate) fn parse_criterion_checks(body: &str) -> Vec<CriterionCheck> {
    let mut out = Vec::new();
    let mut inside = false;
    let mut pending: Option<String> = None;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed == "## Criterion checks" {
            inside = true;
        } else if trimmed.starts_with("## ") {
            inside = false;
            pending = None;
        } else if inside {
            if let Some(item) = trimmed.strip_prefix("- ") {
                pending = Some(item.to_string());
            } else if let Some(cmd) = line.strip_prefix("  check: ") {
                if let Some(criterion) = pending.take() {
                    out.push(CriterionCheck {
                        criterion,
                        command: cmd.to_string(),
                    });
                }
            }
        }
    }
    out
}

/// The execution-side binding validation (8A §3): a check whose trimmed
/// `criterion` text matches no plan acceptance criterion, whose command is
/// empty or multi-line, or whose criterion text is empty, is DROPPED with
/// a reason — identical pattern to [`collect_visuals`]: the body keeps the
/// approved words (never rewritten), the execution side judges binding,
/// and drops never fail the drive. Bound entries carry the trimmed strings
/// (the recorded row key and the `bash -c` command).
fn split_bound_checks(
    checks: &[CriterionCheck],
    criteria: &[String],
) -> (Vec<CriterionCheck>, Vec<(CriterionCheck, String)>) {
    let mut bound = Vec::new();
    let mut dropped = Vec::new();
    for c in checks {
        let criterion = c.criterion.trim();
        let command = c.command.trim();
        if command.is_empty() || c.command.contains('\n') {
            dropped.push((c.clone(), "command is empty or multi-line".to_string()));
        } else if criterion.is_empty() {
            dropped.push((c.clone(), "criterion text is empty".to_string()));
        } else if !criteria.iter().any(|p| p.trim() == criterion) {
            dropped.push((
                c.clone(),
                "criterion text matches no acceptance criterion".to_string(),
            ));
        } else {
            bound.push(CriterionCheck {
                criterion: criterion.to_string(),
                command: command.to_string(),
            });
        }
    }
    (bound, dropped)
}

/// Execute the plan's bound criterion checks against the committed tree
/// (8A §3, criterion evidence record): each bound check runs in the repo's
/// check sandbox — the exact registry-check enforcement surface (env
/// allowlist, no credential, registry-only egress, argv timeout) — and
/// the result is recorded per (task, head, criterion), latest wins, so a
/// re-driven drive re-runs and overwrites (12A recovery; no new event, no
/// migration). FAILING CHECKS CHANGE NOTHING: no state transition, no
/// fix-batch feeding, no push refusal — instrument, not gate (8A §4 M6 P2
/// precedent). Launch/exec errors record an `error` row and continue —
/// evidence never kills the drive (by this point the registered checks
/// have already proven the sandbox launches).
#[allow(clippy::too_many_arguments)]
fn run_criterion_checks(
    cfg: &RepoConfig,
    task_id: u64,
    worktree: &Path,
    head_sha: &str,
    checks: &[CriterionCheck],
    criteria: &[String],
    store: &Store,
    launched: &mut Vec<String>,
    out: &mut dyn Write,
) -> Result<(), FlowError> {
    let (bound, dropped) = split_bound_checks(checks, criteria);
    for (check, reason) in &dropped {
        writeln!(
            out,
            "task {task_id}: criterion check dropped — `{}`: {reason}",
            display_stripped(&check.criterion)
        )?;
    }
    // Container indices sit past the checks + ci_repro band; drives are
    // sequential, so no name collision (the ci_repro path already reuses
    // indices across phases).
    let index_base = cfg.checks.len() + cfg.ci_repro.len();
    for (i, check) in bound.iter().enumerate() {
        let spec = check_spec(cfg, task_id, worktree, index_base + i, &check.command);
        launched.push(spec.container_name.clone());
        let exec = match DockerSandbox::run(&spec, None) {
            Ok(exec) => exec,
            Err(e) => {
                writeln!(
                    out,
                    "task {task_id}: criterion check `{}` errored: {e}",
                    display_stripped(&check.criterion)
                )?;
                store.record_criterion_check(
                    task_id,
                    head_sha,
                    &CriterionResult {
                        criterion: check.criterion.clone(),
                        command: check.command.clone(),
                        status: "error".into(),
                        exit_code: None,
                        output_tail: String::new(),
                        ran_at: Utc::now().to_rfc3339(),
                    },
                )?;
                continue;
            }
        };
        let mut combined = exec.stdout.clone();
        combined.push('\n');
        combined.push_str(&exec.stderr);
        let tail = tail_str(&combined, CHECK_TAIL_BYTES);
        let status = criterion_status(exec.exit_code);
        writeln!(
            out,
            "task {task_id}: criterion check `{}` {status} (exit {}) — `{}`",
            display_stripped(&check.criterion),
            exec.exit_code,
            display_stripped(&check.command)
        )?;
        store.record_criterion_check(
            task_id,
            head_sha,
            &CriterionResult {
                criterion: check.criterion.clone(),
                command: check.command.clone(),
                status: status.to_string(),
                exit_code: Some(exec.exit_code),
                output_tail: tail,
                ran_at: Utc::now().to_rfc3339(),
            },
        )?;
    }
    Ok(())
}

/// The criterion-evidence block the reviewer prompt renders beside the
/// acceptance criteria (8A §3): for each check the plan declares, the
/// recorded result for THIS exact SHA — status + exit code + `ran_at` +
/// output tail. A declared-but-unrecorded check for this SHA renders an
/// explicit "no orchestrator record for this SHA" line: blindness is
/// announced, never dressed as satisfaction (drift-warn precedent, 8A §4).
/// No declared checks ⇒ empty string (the prompt stays byte-identical to
/// the pre-feature shape).
pub(crate) fn criterion_evidence_block(
    store: &Store,
    task_id: u64,
    sha: &str,
    plan_body: &str,
) -> Result<String, FlowError> {
    let declared = parse_criterion_checks(plan_body);
    if declared.is_empty() {
        return Ok(String::new());
    }
    let recorded = store.criterion_results(task_id, sha)?;
    let mut s = String::new();
    for c in &declared {
        s.push_str(&format!("- {}\n", c.criterion));
        s.push_str(&format!("  check: {}\n", c.command));
        // The recorded row key is the trimmed criterion text (the binding
        // validation trims both sides), so match trimmed.
        match recorded.iter().find(|r| r.criterion == c.criterion.trim()) {
            Some(r) => {
                let exit = r
                    .exit_code
                    .map(|e| format!(" (exit {e})"))
                    .unwrap_or_default();
                s.push_str(&format!("  recorded: {}{exit}\n", r.status.to_uppercase()));
                s.push_str(&format!("  ran_at: {}\n", r.ran_at));
                if !r.output_tail.trim().is_empty() {
                    s.push_str("  output tail:\n");
                    for line in r.output_tail.trim_end().lines() {
                        s.push_str("    ");
                        s.push_str(line);
                        s.push('\n');
                    }
                }
            }
            None => {
                s.push_str("  recorded: no orchestrator record for this SHA\n");
            }
        }
    }
    Ok(s)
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

/// One planner invocation's outcome (14A v2): the interactive `factory
/// run` loop and the daemon's resumable planning drive BOTH consume this,
/// so launch + verdict parse exist exactly once. The caller owns event
/// recording and plan-version persistence (the interactive loop records
/// as it goes; the worker parks on the outcome).
#[derive(Debug, Clone)]
pub enum PlannerCycle {
    /// The planner needs human input: park as `AwaitingAnswer`.
    Ask {
        run_id: String,
        questions: Vec<String>,
    },
    /// The planner produced a plan: the caller persists the version and
    /// parks as `AwaitingPlanApproval`.
    Plan {
        run_id: String,
        body: String,
        hash: String,
        tier: RiskTier,
        scope_paths: Vec<String>,
        acceptance_criteria: Vec<String>,
        protected_path_decls: Vec<String>,
        /// The verdict's bound criterion checks (8A §3): they ride inside
        /// the hash-bound body — the canonical carrier the execution side
        /// parses back — this field mirrors the verdict for callers that
        /// persist or re-assemble plan versions.
        criterion_checks: Vec<CriterionCheck>,
        /// P2 complexity gate (modulation plan §3): `Some(note)` when the
        /// plan is complex (over the size or requirement threshold) but
        /// carries no complete `REQ-*` → check matrix — the note is the
        /// refusal message the re-plan sees. `None` = the plan passed the
        /// gate (or the gate is dark and never evaluated). The CALLER
        /// decides the consequence from the policy: live refuses (record +
        /// re-plan, nothing stored), shadow records `refused: false` and
        /// the plan proceeds.
        matrix_refusal: Option<String>,
    },
}

/// A single planner cycle: role prompt + task + repo + stored clarification
/// transcript + human change notes go in; one `agent_runs` row is booked;
/// the parsed verdict comes back as [`PlannerCycle`]. No events, no plan
/// rows: those belong to the caller's loop shape.
#[allow(clippy::too_many_arguments)]
pub fn planner_once(
    cfg: &RepoConfig,
    prompt: &str,
    omp: &mut OmpAdapter,
    store: &Store,
    prompts_dir: &Path,
    traces_dir: &Path,
    llm_endpoint: Option<&str>,
    task_id: u64,
    seq: u64,
    transcript: &[(String, String)],
    change_notes: &[String],
) -> Result<PlannerCycle, FlowError> {
    let role_prompt = read_prompt_file(prompts_dir, "planner.md")?;
    let mut launch = planner_launch(cfg, traces_dir, task_id, seq, llm_endpoint)?;
    // Progressive tool disclosure (gap 7): stage the pinned overlay +
    // block for this launch; catalog missing = None = baseline launch.
    launch.tool_disclosure = stage_tool_disclosure(prompts_dir, traces_dir, task_id);
    let mut text = format!(
        "{role_prompt}\n\n## Task\n\n{prompt}\n\n## Repo\n\nname: `{}`\nbase branch: `{}`",
        cfg.name, cfg.base_branch
    );
    // P3.10: the orchestrator-owned staged-skills catalog rides after
    // the Repo section; a missing/malformed catalog yields no block and
    // the prompt stays byte-identical to the pre-staging shape.
    if let Some(block) = staged_skills().and_then(|staged| skills_prompt_block(&staged.packages)) {
        text.push_str("\n\n");
        text.push_str(&block);
    }
    if !transcript.is_empty() {
        text.push_str("\n\n## Clarification transcript\n");
        for (q, a) in transcript {
            text.push_str(&format!("\nQ: {q}\nA: {a}\n"));
        }
    }
    if !change_notes.is_empty() {
        text.push_str("\n\n## Human change requests (latest plan was rejected with these)\n");
        for n in change_notes {
            text.push_str(&format!("\n- {n}\n"));
        }
    }
    // P2 plan gate: an unanswered complexity-gate refusal rides the next
    // planner run (the replay is the source of truth — a refusal a
    // `PlanGenerated` has superseded is history, never re-injected). The
    // model cannot find its own errors: the note names the missing matrix
    // rows, and this run is the correction opportunity.
    if gates::GatePolicy::of(cfg).enabled {
        if let Some(note) = gates::latest_unanswered_refusal(
            &store.replay(task_id)?,
            &format!("factory-task{task_id}-planner-"),
            |ev| matches!(ev, TaskEvent::PlanGenerated { .. }),
        ) {
            text.push_str(&format!(
                "\n\n## Plan gate refusal (your previous plan did not bind)\n\n{note}\n\n\
                 Re-plan: carry the `requirements` matrix (rows of {{id, requirement, check}}) \
                 and the `shared_contracts` the refusal names — the plan is refused again \
                 without them.\n"
            ));
        }
    }
    // The planner always escaped `agent_runs` (budget.rs's "known accounting
    // gap"): planning tokens were invisible to `usage()`, the budget gate,
    // and the Laya export, while implementer/reviewer/pr-agent runs were all
    // booked. Record it here. run_id comes from `next_attempt`, NOT the
    // loop-local `seq`: `seq` restarts on every `plan_and_approve` call
    // (drift re-plans) and `run_id` is the `agent_runs` PRIMARY KEY, so a
    // re-plan would collide on a seq id.
    let planner_attempt = store.next_attempt(task_id, "planner")?;
    let planner_run_id = format!("factory-task{task_id}-planner-{planner_attempt}");
    store.start_run(task_id, &planner_run_id, planner_attempt, "planner")?;
    let result = omp.run_role(&launch, &text, AGENT_TIMEOUT_SECS)?;
    store.finish_run(
        &planner_run_id,
        match result.status {
            RunStatus::Completed => RunStatusName::Completed,
            RunStatus::Interrupted => RunStatusName::Interrupted,
            RunStatus::Failed => RunStatusName::Failed,
        },
        None,
        Some(result.tool_trace_path.as_str()),
        Some(result.usage.tokens as i64),
        Some(result.usage.tool_calls as i64),
    )?;
    if result.status != RunStatus::Completed {
        return Err(FlowError::Agent(RuntimeError::Launch(format!(
            "planner run {} finished as {:?} (trace {})",
            launch.container_name, result.status, result.tool_trace_path
        ))));
    }
    let verdict = parse_planner(&result.output)?;
    match verdict.status.as_str() {
        "ask" => Ok(PlannerCycle::Ask {
            run_id: launch.container_name.clone(),
            questions: verdict.questions,
        }),
        "plan" => {
            let tier = map_tier(verdict.tier.as_deref().unwrap_or(""))?;
            let summary = verdict.summary.clone().unwrap_or_default();
            // The PR/commit title, bound into the body as its first heading:
            // approving the plan approves the exact title that ships.
            let title = plan_title_from_summary(&summary, verdict.title.as_deref());
            let scope_paths = verdict.scope_paths.clone().unwrap_or_default();
            let protected = verdict.protected_path_decls.clone().unwrap_or_default();
            let criteria = verdict.acceptance_criteria.clone().unwrap_or_default();
            let criterion_checks = verdict.criterion_checks.clone().unwrap_or_default();
            let requirements = verdict.requirements.clone().unwrap_or_default();
            let shared_contracts = verdict.shared_contracts.clone().unwrap_or_default();
            if scope_paths.is_empty() || criteria.is_empty() {
                return Err(FlowError::Plan(
                    "plan verdict carries no scope_paths or acceptance_criteria".into(),
                ));
            }
            let body = assemble_plan_md(
                &title,
                &summary,
                &scope_paths,
                &protected,
                &criteria,
                &criterion_checks,
                &requirements,
                &shared_contracts,
            );
            let hash = hash_body(&body);
            // P2 complexity gate (policy-gated): a complex plan must carry
            // the `REQ-*` → check matrix. The gate reads the ASSEMBLED
            // body (the rendered sections are the machine-checkable form)
            // and the verdict's structured rows; the refusal note rides
            // the re-plan through the replay. Dark => never evaluated.
            let matrix_refusal = if gates::GatePolicy::of(cfg).enabled {
                factory_core::requirement::plan_matrix_gate(&body, &requirements)
            } else {
                None
            };
            Ok(PlannerCycle::Plan {
                run_id: launch.container_name.clone(),
                body,
                hash,
                tier,
                scope_paths,
                acceptance_criteria: criteria,
                protected_path_decls: protected,
                criterion_checks,
                matrix_refusal,
            })
        }
        other => Err(FlowError::Plan(format!(
            "planner status {other:?} is not ask|plan"
        ))),
    }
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
    yolo: bool,
    omp: &mut OmpAdapter,
    store: &Store,
    prompts_dir: &Path,
    traces_dir: &Path,
    llm_endpoint: Option<&str>,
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
    // Seed from stored answers (14A): a daemon-mode re-drive after a CLI /
    // Discord answer starts here — without this the planner re-asks the
    // same question forever, because the transcript used to be
    // process-memory only. Best-effort: an unreadable store seeds empty
    // (pre-14A DBs have no rows), never a failed drive.
    let mut transcript: Vec<(String, String)> = store.task_answers(rec.task_id).unwrap_or_default();
    let mut change_notes: Vec<String> = Vec::new();
    let mut cycles: u64 = 0;
    let mut version: u64 = 0;

    loop {
        let seq = version + cycles + 1;
        match planner_once(
            cfg,
            prompt,
            omp,
            store,
            prompts_dir,
            traces_dir,
            llm_endpoint,
            rec.task_id,
            seq,
            &transcript,
            &change_notes,
        )? {
            PlannerCycle::Ask { run_id, questions } => {
                // The planner container is ours to clean (12A §5): track it
                // so `finish_drive` removes it on every exit path.
                launched.push(run_id.clone());
                if cycles >= MAX_PLAN_CYCLES {
                    // `Escalated` is illegal from Planning/Planning-answer
                    // states; the taxonomy's route there from any state is a
                    // run failure whose kind decides escalate (12A). Loop
                    // exhaustion is a budget event, so BudgetExhaustion is
                    // the honest kind.
                    rec.record(
                        "planner_run_failed",
                        TaskEvent::AgentRunFailed {
                            run_id: format!("factory-task{}-planner-{seq}", rec.task_id),
                            kind: FailureKind::BudgetExhaustion,
                        },
                    )?;
                    finish_drive(launched)?;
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
                        run_id: run_id.clone(),
                    },
                )?;
                // The packet was enqueued by `record_in` with a placeholder
                // body (the store never saw the verdict); replace it with
                // the real questions while still pending, before the bridge
                // drains.
                let questions_body = questions
                    .iter()
                    .enumerate()
                    .map(|(i, q)| format!("{}. {q}", i + 1))
                    .collect::<Vec<_>>()
                    .join("\n");
                let packet_title = format!(
                    "Answer needed? Task {}: {} question(s)",
                    rec.task_id,
                    questions.len()
                );
                let packet_body = format!("**Problem:** Planner needs {} answer(s) before it can plan.\n{questions_body}\n**Solution:** Reply in this thread (one answer per question); the daemon re-plans with them.", questions.len());
                let _ = store.enrich_answer_packet(rec.task_id, &packet_title, &packet_body);
                let answers = collect_answers(&questions, input, out)?;
                for (q, a) in questions.iter().zip(answers) {
                    transcript.push((q.clone(), a));
                }
                rec.record("answered", TaskEvent::Answered { actor: actor_id() })?;
                continue;
            }
            PlannerCycle::Plan {
                body,
                hash,
                tier,
                scope_paths,
                acceptance_criteria,
                protected_path_decls,
                // The bound checks ride inside the hash-bound body (the
                // canonical carrier); the cycle field mirrors the verdict —
                // nothing else in the interactive loop consumes them.
                criterion_checks: _,
                // P2 complexity gate: the caller decides the consequence
                // (live refuses + re-plans; shadow records and proceeds).
                matrix_refusal,
                run_id,
            } => {
                launched.push(run_id.clone());
                if let Some(note) = matrix_refusal {
                    let refused = gates::GatePolicy::of(cfg).live();
                    rec.record_keyed(
                        &format!("verdict_gate:{run_id}"),
                        TaskEvent::VerdictGateRefused {
                            run_id: run_id.clone(),
                            gate: gates::GATE_PLAN.to_string(),
                            reason: note,
                            refused,
                        },
                    )?;
                    if refused {
                        // The plan does not bind: nothing stored, the
                        // cycle budget spends, and the next run's prompt
                        // carries the refusal note (injected by
                        // `planner_once` from the replay).
                        if cycles >= MAX_PLAN_CYCLES {
                            rec.record(
                                "planner_run_failed",
                                TaskEvent::AgentRunFailed {
                                    run_id: format!("factory-task{}-planner-{seq}", rec.task_id),
                                    kind: FailureKind::BudgetExhaustion,
                                },
                            )?;
                            finish_drive(launched)?;
                            return Ok(ApprovalPhase::Finished(RunOutcome {
                                pr: None,
                                state: rec.state()?,
                                plan_hash: String::new(),
                                pr_url: String::new(),
                            }));
                        }
                        cycles += 1;
                        writeln!(
                            out,
                            "task {}: plan refused by the complexity gate — re-planning \
                             (cycle {} of {MAX_PLAN_CYCLES})",
                            rec.task_id, cycles
                        )?;
                        continue;
                    }
                    // Shadow: recorded `refused: false`, the plan proceeds.
                }
                version += 1;
                // The plan body becomes a stored row BEFORE it is an event:
                // approval binds to `(row id, hash)` and the daemon reads
                // the implementation contract from storage, never from this
                // process's memory. The verdict's protected-path
                // declarations ride as the row's `protected_path_decls`
                // column (11A §3): the pre-PR gate judges every future
                // protected touch against THIS approved row, outside the
                // worktree — the planner declares, the machine enforces.
                let plan_id = store.insert_plan_version(
                    rec.task_id,
                    &hash,
                    &body,
                    tier,
                    &scope_paths,
                    &acceptance_criteria,
                    &protected_path_decls,
                )?;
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
                    "\n----- plan v{version} (tier {tier:?}, hash `{hash}`) -----\n{}",
                    display_stripped(&body)
                )?;
                // YOLO mode (owner directive): skip the human approval
                // prompt and record the approval here — the same
                // transactional path, actor "yolo" (8A §4 binding intact:
                // the approval still binds to this exact plan version).
                if yolo {
                    if !yolo_approve(store, rec.task_id, out)? {
                        return Err(FlowError::Plan(format!(
                            "task {}: plan v{plan_id} left pending before yolo approval",
                            rec.task_id
                        )));
                    }
                    return Ok(ApprovalPhase::Approved(ApprovedPlan { hash }));
                }
                match approval_loop(input, out)? {
                    Approval::Approve => {
                        // The same transactional path `factory approve`
                        // uses: approvals row + `PlanApproved` under the
                        // canonical key, so a later CLI approval finds
                        // nothing pending — never a second event.
                        if !store.approve_plan(rec.task_id, &actor_id())? {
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
                                actor: actor_id(),
                            },
                        )?;
                        finish_drive(launched)?;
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
                            finish_drive(launched)?;
                            return Ok(ApprovalPhase::Finished(RunOutcome {
                                pr: None,
                                state: rec.state()?,
                                plan_hash: hash,
                                pr_url: String::new(),
                            }));
                        }
                        cycles += 1;
                        change_notes.push(notes.clone());
                        rec.record(
                            "changes_requested",
                            TaskEvent::ChangesRequested {
                                plan_version_id: plan_id,
                                notes,
                            },
                        )?;
                        continue;
                    }
                }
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

/// This repo's A2 drift observation from the aggregate `factory status`
/// prints: `Some((drifted, total))` when the repo carries tasks, `None` when
/// it has none (no denominator) or the aggregate could not be read. `None`
/// removes the drift sentence; it never touches the drive.
fn repo_drift(store: &Store, repo: &str) -> Option<(usize, usize)> {
    store
        .drift_stats()
        .ok()?
        .into_iter()
        .find(|(name, _, _)| name == repo)
        .map(|(_, drifted, total)| (drifted, total))
}

/// The M6 P2 scope-tightening sentence, keyed to the same registry knob
/// (`drift_warn_threshold`) the approve voice reads, through the same core
/// predicate ([`RepoConfig::drift_warns`]) — one rule, two surfaces. Placed
/// immediately BEFORE the approved-plan block (so it reads as a rule about
/// the scope below it, not as part of the role text), and worded as the
/// mechanical fact it is: touching a path outside the declaration parks the
/// task, which is the round this sentence is trying to save.
fn scope_discipline_note(cfg: &RepoConfig, drifted: usize, total: usize) -> Option<String> {
    let (rate, threshold) = cfg.drift_warns(drifted, total)?;
    Some(format!(
        "## Scope discipline (read before you touch anything)\n\n\
         Across all recorded tasks in this repo, {drifted} of {total} drifted out of their approved \
         scope (rate {rate:.2}, threshold {threshold:.2} {}). That denominator is every task the \
         store has ever held for the repo, not a recent window — it is the repo's record, and this \
         is the round it is asking you to keep off it. Touch ONLY the paths the approved plan \
         declares: a single path outside them revokes the approval and parks the task for a fresh \
         plan, approve and review round. If the work genuinely needs another file, do not touch it \
         — say so in your summary and let the human widen the scope.\n\n",
        cfg.drift_warn_threshold_source()
    ))
}

/// The implementer prompt assembly, extracted so the drift sentence's
/// position is pinned by a test rather than asserted by eye: role text,
/// then the optional staged-skills catalog block (P3.10), then the
/// optional drift rule, then the approved plan, the task, and the fix
/// packet. Byte-identical to the pre-M6 format when no note is given;
/// the skills block sits between role text and drift rule so the drift
/// sentence keeps its adjacency to the scope it governs.
fn implementer_prompt(
    base_prompt: &str,
    plan_hash: &str,
    plan_body: &str,
    task_prompt: &str,
    fix_packet: &str,
    drift_note: Option<&str>,
    skills_note: Option<&str>,
) -> String {
    let note = drift_note.unwrap_or_default();
    let skills = skills_note.unwrap_or_default();
    format!(
        "{base_prompt}\n\n{skills}{note}## Approved plan (hash `{plan_hash}`)\n\n{plan_body}\n\n## Task\n\n{task_prompt}\n{fix_packet}"
    )
}

/// Process-wide serialization for the env-override launch tests (the
/// worker.rs nit-22 guard): `set_var`/`remove_var` are process-global
/// and `agent_mounts` reads the `FACTORY_OMP_CONFIG`/`FACTORY_OMP_MODELS`
/// overrides at call time. The flow's agent-mount tests AND the review
/// crate's launch-chain test stage the SAME knobs, so they serialize on
/// THIS lock (test-only, crate-shared: inside a private `mod tests` a
/// `pub(crate)` item is unnameable from sibling modules). Poisoned lock =
/// a holder panicked mid-mutation; every holder sets what it needs
/// first, so proceed.
#[cfg(test)]
pub(crate) static MOUNTS_ENV_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Env-fixture staging for the launch builders' `agent_mounts` step:
/// 600-mode omp config sources (the exact shape that broke the old bind)
/// under the env overrides the builders read. Shared by the flow's
/// agent-mount tests and review's launch-chain test.
#[cfg(test)]
pub(crate) fn stage_omp_config_fixtures(dir: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let cfg_src = dir.join("cfg-src.yml");
    let models_src = dir.join("models-src.yml");
    std::fs::write(&cfg_src, "providers: fixture\n").expect("cfg");
    std::fs::write(&models_src, "models: fixture\n").expect("models");
    std::fs::set_permissions(&cfg_src, std::fs::Permissions::from_mode(0o600)).expect("cfg mode");
    std::fs::set_permissions(&models_src, std::fs::Permissions::from_mode(0o600))
        .expect("models mode");
    std::env::set_var("FACTORY_OMP_CONFIG", &cfg_src);
    std::env::set_var("FACTORY_OMP_MODELS", &models_src);
    // The memories mount resolves $FACTORY_OMP_MEMORIES or a HOST path
    // (/home/factory/...) the gate container cannot create (root-owned
    // /home, uid-mapped build) — every launch test needs it isolated.
    std::env::set_var("FACTORY_OMP_MEMORIES", dir.join("memories"));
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
        let a = assemble_plan_md(
            "Add the field",
            "add a field",
            &scope,
            &protected,
            &criteria,
            &[],
            &[],
            &[],
        );
        let b = assemble_plan_md(
            "Add the field",
            "add a field",
            &scope,
            &protected,
            &criteria,
            &[],
            &[],
            &[],
        );
        assert_eq!(hash_body(&a), hash_body(&b));
        assert_eq!(hash_body(&a).len(), 64);
        // The title is the FIRST heading — approval binds the exact title
        // that ships, and `plan_title` reads it back out.
        assert!(a.starts_with("# Add the field\n"), "{a}");
        assert_eq!(plan_title(&a), "Add the field");
        // A different title is a different approval.
        assert_ne!(
            hash_body(&a),
            hash_body(&assemble_plan_md(
                "Ship the field",
                "add a field",
                &scope,
                &protected,
                &criteria,
                &[],
                &[],
                &[]
            ))
        );
        assert!(a.contains("add a field") && a.contains("src/api/**") && a.contains("Dockerfile"));
        assert!(a.contains("cargo test green"));
        let no_protected =
            assemble_plan_md("Add the field", "x", &scope, &[], &criteria, &[], &[], &[]);
        assert!(no_protected.contains("- none"));
        assert_ne!(hash_body(&a), hash_body(&no_protected));
    }

    #[test]
    fn assemble_plan_md_criterion_checks_ride_inside_the_hash() {
        let scope = s(&["src/**"]);
        let criteria = s(&["cargo test green", "grep finds the marker"]);
        let checks = vec![factory_core::criterion::CriterionCheck {
            criterion: "cargo test green".into(),
            command: "cargo test --workspace".into(),
        }];
        let without = assemble_plan_md("T", "sum", &scope, &[], &criteria, &[], &[], &[]);
        let with = assemble_plan_md("T", "sum", &scope, &[], &criteria, &checks, &[], &[]);
        // The section renders after the criteria: criterion + command,
        // verbatim (the approval surface shows exactly what runs).
        assert!(with.contains("## Criterion checks"));
        assert!(with.contains("- cargo test green\n  check: cargo test --workspace\n"));
        // Riding the hash changes the approval: same words, different
        // hash — approving the plan approves the exact commands that run.
        assert_ne!(hash_body(&without), hash_body(&with));
        // Zero checks ⇒ byte-identical to the pre-change assembly.
        assert_eq!(
            without,
            assemble_plan_md("T", "sum", &scope, &[], &criteria, &[], &[], &[])
        );
        // Malformed entries drop deterministically inside assembly: empty
        // command, multi-line command, empty criterion ⇒ no section at
        // all (the visuals precedent: invalid claims drop, never fail).
        let malformed = vec![
            factory_core::criterion::CriterionCheck {
                criterion: "x".into(),
                command: String::new(),
            },
            factory_core::criterion::CriterionCheck {
                criterion: "y".into(),
                command: "line1\nline2".into(),
            },
            factory_core::criterion::CriterionCheck {
                criterion: "  ".into(),
                command: "true".into(),
            },
        ];
        assert_eq!(
            assemble_plan_md("T", "sum", &scope, &[], &criteria, &malformed, &[], &[]),
            without
        );
        // The criteria parser still sees only the criteria section: the
        // new `## ` heading terminates it.
        assert_eq!(parse_acceptance_criteria(&with), criteria);
        // Round-trip: the parser reads back exactly what assembly rendered.
        assert_eq!(parse_criterion_checks(&with), checks);
    }

    #[test]
    fn criterion_checks_survive_delta_bodies() {
        let checks = vec![factory_core::criterion::CriterionCheck {
            criterion: "green".into(),
            command: "cargo test".into(),
        }];
        let body = assemble_plan_md(
            "T",
            "sum",
            &s(&["src/**"]),
            &[],
            &s(&["green"]),
            &checks,
            &[],
            &[],
        );
        // Scope-drift and protected-path deltas append AFTER the body: the
        // section survives intact — the approved commands ride every
        // extension of the same plan.
        let extended = extend_plan_md(&body, &s(&["extra/**"]));
        assert_eq!(parse_criterion_checks(&extended), checks);
        let prot = extend_plan_md_protected(&body, &s(&["Makefile"]), &s(&["Makefile"]));
        assert_eq!(parse_criterion_checks(&prot), checks);
        // The criteria parser is untouched by either.
        assert_eq!(parse_acceptance_criteria(&extended), s(&["green"]));
        assert_eq!(parse_acceptance_criteria(&prot), s(&["green"]));
    }

    #[test]
    fn split_bound_checks_drops_unbound_and_malformed() {
        let criteria = s(&["cargo test green"]);
        let checks = vec![
            // Bound: trimmed exact-text match; trimmed strings kept.
            factory_core::criterion::CriterionCheck {
                criterion: " cargo test green ".into(),
                command: "cargo test --workspace".into(),
            },
            // Dropped: matches no acceptance criterion.
            factory_core::criterion::CriterionCheck {
                criterion: "not a criterion".into(),
                command: "true".into(),
            },
            // Dropped: empty command.
            factory_core::criterion::CriterionCheck {
                criterion: "cargo test green".into(),
                command: String::new(),
            },
            // Dropped: multi-line command.
            factory_core::criterion::CriterionCheck {
                criterion: "cargo test green".into(),
                command: "a\nb".into(),
            },
            // Dropped: empty criterion text.
            factory_core::criterion::CriterionCheck {
                criterion: "   ".into(),
                command: "true".into(),
            },
        ];
        let (bound, dropped) = split_bound_checks(&checks, &criteria);
        assert_eq!(
            bound,
            vec![factory_core::criterion::CriterionCheck {
                criterion: "cargo test green".into(),
                command: "cargo test --workspace".into(),
            }]
        );
        assert_eq!(dropped.len(), 4);
        // Every drop carries a reason (the warning line names it).
        assert!(dropped.iter().all(|(_, reason)| !reason.is_empty()));
    }

    #[test]
    fn criterion_evidence_block_renders_records_and_announces_blindness() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "factory-flow-criterion-{}-{}-{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("open");
        let id = store.create_task("p", "r").expect("task");
        let checks = vec![
            factory_core::criterion::CriterionCheck {
                criterion: "green".into(),
                command: "cargo test".into(),
            },
            factory_core::criterion::CriterionCheck {
                criterion: "marker".into(),
                command: "grep -r marker src".into(),
            },
        ];
        let body = assemble_plan_md(
            "T",
            "sum",
            &s(&["src/**"]),
            &[],
            &s(&["green", "marker"]),
            &checks,
            &[],
            &[],
        );
        // No declared checks ⇒ empty block (prompt byte-identical to before).
        let plain = assemble_plan_md(
            "T",
            "sum",
            &s(&["src/**"]),
            &[],
            &s(&["green"]),
            &[],
            &[],
            &[],
        );
        assert_eq!(
            criterion_evidence_block(&store, id, "sha1", &plain).unwrap(),
            ""
        );
        // Declared but nothing recorded for this SHA ⇒ every check
        // announces the blindness line — never dressed as satisfaction.
        let block = criterion_evidence_block(&store, id, "sha1", &body).unwrap();
        assert_eq!(
            block.matches("no orchestrator record for this SHA").count(),
            2
        );
        // Record one ⇒ it renders command/status/exit/tail; the other
        // still announces.
        store
            .record_criterion_check(
                id,
                "sha1",
                &factory_store::CriterionResult {
                    criterion: "green".into(),
                    command: "cargo test".into(),
                    status: "pass".into(),
                    exit_code: Some(0),
                    output_tail: "test result: ok".into(),
                    ran_at: "2026-12-16T00:00:00Z".into(),
                },
            )
            .expect("record");
        let block = criterion_evidence_block(&store, id, "sha1", &body).unwrap();
        assert!(block.contains("- green\n  check: cargo test\n"), "{block}");
        assert!(block.contains("recorded: PASS (exit 0)"), "{block}");
        assert!(block.contains("ran_at: 2026-12-16T00:00:00Z"), "{block}");
        assert!(block.contains("output tail:"), "{block}");
        assert!(block.contains("test result: ok"), "{block}");
        assert!(
            block.contains("no orchestrator record for this SHA"),
            "{block}"
        );
        // A different SHA has no rows ⇒ blindness again (SHA-bound).
        let block2 = criterion_evidence_block(&store, id, "sha2", &body).unwrap();
        assert_eq!(
            block2
                .matches("no orchestrator record for this SHA")
                .count(),
            2
        );
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn protected_extension_names_every_path_and_forces_tier3() {
        // The delta body the pre-PR gate parks on: approved words verbatim,
        // the intersecting paths listed, the CI pattern declaration line,
        // and the Tier3 forced-rollback note IN the hashed body — the tier
        // emphasis is approval-bound, not a log line (11A §3, 8A §4). The
        // patterns ride the body because the hash must bind what the CI
        // judge will read (finding 6).
        let base = assemble_plan_md(
            "T",
            "add a field",
            &s(&["src/api/**"]),
            &[],
            &s(&["green"]),
            &[],
            &[],
            &[],
        );
        let paths = s(&["Makefile", ".github/workflows/ci.yml"]);
        let patterns = s(&["Makefile", ".github/workflows/**"]);
        let extended = extend_plan_md_protected(&base, &paths, &patterns);
        assert!(extended.starts_with(base.trim_end()));
        assert!(extended.contains("## Protected paths touched"));
        assert!(extended.contains("- `Makefile`"));
        assert!(extended.contains("- `.github/workflows/ci.yml`"));
        let seg = extended
            .split(factory_verify::PROTECTED_DECL_MARKER)
            .nth(1)
            .expect("delta carries the CI marker line");
        assert!(seg.contains(".github/workflows/**"), "{seg}");
        assert!(extended.contains("Tier3"));
        assert_ne!(
            hash_body(&extended),
            hash_body(&base),
            "delta is hash-distinct"
        );
        // Same inputs, same bytes (the hash binds the approval).
        assert_eq!(
            hash_body(&extended),
            hash_body(&extend_plan_md_protected(&base, &paths, &patterns))
        );
        // parse_acceptance_criteria keeps seeing the original criteria
        // section, untouched by the appended one.
        assert_eq!(parse_acceptance_criteria(&extended), s(&["green"]));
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

    // ---------------------------------------------------------------- store-integration guards

    use std::sync::atomic::AtomicU64;
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_store(tag: &str) -> (Store, std::path::PathBuf) {
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "factory-flow-test-{}-{n}-{}.sqlite3",
            std::process::id(),
            tag,
        ));
        let _ = std::fs::remove_file(&path);
        (Store::open(&path).expect("open"), path)
    }

    fn clean(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[test]
    fn yolo_approve_records_actor_yolo_and_noops_when_nothing_pending() {
        // YOLO mode (owner directive): the same transactional approval
        // `factory approve` uses, but the actor is "yolo" so the audit
        // trail names the mode; a second call with nothing pending is a
        // no-op, never a second event.
        let (store, db_path) = temp_store("yolo-approve");
        let id = store.create_task("ship it", "r").expect("create");
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                "planning_started:r1",
            )
            .expect("planning");
        let plan_id = store
            .insert_plan_version(
                id,
                "h1",
                "# Do the thing",
                RiskTier::Tier2,
                &["src/**".into()],
                &["tests pass".into()],
                &[],
            )
            .expect("plan");
        store
            .record(
                id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: plan_id,
                    hash: "h1".into(),
                    tier: RiskTier::Tier2,
                },
                &format!("plan_generated:{id}:{plan_id}"),
            )
            .expect("generated");
        assert_eq!(
            store.project(id).expect("p").state,
            TaskState::AwaitingPlanApproval
        );
        let mut out = Vec::new();
        assert!(yolo_approve(&store, id, &mut out).expect("approve"));
        assert_eq!(store.project(id).expect("p").state, TaskState::Approved);
        let log = String::from_utf8(out).expect("utf8");
        assert!(log.contains("yolo"), "approval named the mode: {log}");
        assert!(
            store.replay(id).expect("replay").iter().any(
                |r| matches!(&r.event, TaskEvent::PlanApproved { actor, .. } if actor == "yolo")
            ),
            "approval row carries actor yolo"
        );
        let mut out2 = Vec::new();
        assert!(
            !yolo_approve(&store, id, &mut out2).expect("noop"),
            "nothing pending"
        );
        clean(&db_path);
    }

    /// Walk a fresh row to `Implementing` through the store (the same
    /// events and canonical keys a real drive appended).
    fn to_implementing(store: &Store, id: u64) {
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: format!("r{id}"),
                },
                &format!("planning:{id}"),
            )
            .expect("planning");
        store
            .record(
                id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier2,
                },
                &format!("plan_generated:{id}:1"),
            )
            .expect("plan");
        store
            .record(
                id,
                &TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                &format!("plan_approved:{id}:1"),
            )
            .expect("approve");
        store
            .record(
                id,
                &TaskEvent::ImplementationStarted {
                    run_id: format!("factory-task{id}-implementer-1"),
                },
                &format!("impl:factory-task{id}-implementer-1"),
            )
            .expect("impl");
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Implementing
        );
    }

    /// The M6 P2 registry fixture: `drifty` carries no threshold (the shipped
    /// default 0.4 governs), `tidy` raises its own to 0.9, `clean` is default
    /// with no drifted tasks.
    const DRIFT_REGISTRY: &str = r#"
[[repos]]
name = "drifty"
github = { owner = "tester", repo = "Drifty" }
checkout = "/src/Drifty"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["cargo test --workspace"]
protected_paths = []
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = []
reviewers = ["correctness"]
registries = ["crates.io"]
egress_allow = []
secrets = []

[[repos]]
name = "tidy"
github = { owner = "tester", repo = "Tidy" }
checkout = "/src/Tidy"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["cargo test --workspace"]
protected_paths = []
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = []
reviewers = ["correctness"]
registries = ["crates.io"]
egress_allow = []
secrets = []
drift_warn_threshold = 0.9

[[repos]]
name = "clean"
github = { owner = "tester", repo = "Clean" }
checkout = "/src/Clean"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["cargo test --workspace"]
protected_paths = []
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = []
reviewers = ["correctness"]
registries = ["crates.io"]
egress_allow = []
secrets = []
"#;

    /// A minimal registry entry for the model-chain launch tests (gap
    /// P1.1): no `[repos.models]` table — the tests append one.
    const MODEL_CHAIN_REGISTRY: &str = r#"
[[repos]]
name = "chainrepo"
github = { owner = "tester", repo = "ChainRepo" }
checkout = "/src/ChainRepo"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = []
protected_paths = []
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = []
reviewers = ["correctness"]
registries = []
egress_allow = []
secrets = []
"#;

    fn drift_repo(name: &str) -> RepoConfig {
        factory_core::repo::parse_registry(DRIFT_REGISTRY)
            .expect("drift fixture registry parses")
            .into_iter()
            .find(|c| c.name == name)
            .expect("fixture entry")
    }

    /// `agent_env` injects `CARGO_TARGET_DIR` only for cargo repos; the
    /// universal `GIT_TERMINAL_PROMPT` rides in either way. This gate is
    /// what stops a non-cargo repo's container from receiving an env
    /// assignment its allowlist correctly omits (the discord-bot loop).
    #[test]
    fn agent_env_gates_cargo_target_dir_on_the_repo_flag() {
        let on = agent_env(true);
        assert!(on.iter().any(|(k, _)| k == "CARGO_TARGET_DIR"));
        assert!(on.iter().any(|(k, _)| k == "GIT_TERMINAL_PROMPT"));
        let off = agent_env(false);
        assert!(
            !off.iter().any(|(k, _)| k == "CARGO_TARGET_DIR"),
            "a non-cargo repo must not receive CARGO_TARGET_DIR"
        );
        assert!(off.iter().any(|(k, _)| k == "GIT_TERMINAL_PROMPT"));
    }

    /// The status preview (`effective_spec`) mirrors the real launch: a
    /// `cargo = false` repo projects no cargo cache volumes and no
    /// `CARGO_TARGET_DIR`; a `cargo = true` repo keeps both.
    #[test]
    fn effective_spec_drops_cargo_env_and_caches_for_a_non_cargo_repo() {
        let mut cfg = drift_repo("drifty"); // fixture parses with cargo defaulting to true
        let on = effective_spec(&cfg, None, 1, TaskState::Implementing).expect("spec");
        assert!(on
            .cache_volumes
            .iter()
            .any(|c| c.name.contains("cargo-registry")));
        assert!(on
            .env_assignments
            .iter()
            .any(|(k, _)| k == "CARGO_TARGET_DIR"));
        cfg.cargo = false;
        let off = effective_spec(&cfg, None, 1, TaskState::Implementing).expect("spec");
        assert!(
            off.cache_volumes.is_empty(),
            "a non-cargo repo gets no cargo caches"
        );
        assert!(!off
            .env_assignments
            .iter()
            .any(|(k, _)| k == "CARGO_TARGET_DIR"));
        assert!(off
            .env_assignments
            .iter()
            .any(|(k, _)| k == "GIT_TERMINAL_PROMPT"));
    }

    #[test]
    fn checkout_store_mounts_writable_shape_keeps_config_and_hooks_readonly() {
        // 2026-12-11 audit finding 1: the implementer needs RW git
        // subtrees to commit in-container, but `.git/config` and
        // `.git/hooks` must stay under the RO base so no planted hook
        // or config can execute daemon-side.
        let cfg = drift_repo("drifty");
        let mounts = checkout_store_mounts(&cfg, 7, true);
        assert_eq!(mounts.len(), 5, "RO base + 4 RW submounts: {mounts:?}");
        assert!(mounts[0].read_only && mounts[0].repo_store && mounts[0].host == cfg.checkout);
        let rw: Vec<String> = mounts
            .iter()
            .filter(|m| !m.read_only)
            .map(|m| m.host.to_string_lossy().into_owned())
            .collect();
        for sub in [
            ".git/objects",
            ".git/refs/heads/factory",
            ".git/logs/refs/heads/factory",
            ".git/worktrees/task-7",
        ] {
            assert!(
                rw.iter().any(|p| p.ends_with(sub)),
                "{sub} must be RW: {rw:?}"
            );
        }
        for protected in [".git/config", ".git/hooks"] {
            let target = cfg.checkout.join(protected);
            assert!(
                !mounts
                    .iter()
                    .filter(|m| !m.read_only)
                    .any(|m| target.starts_with(&m.host)),
                "{protected} must not sit under any RW mount"
            );
        }
        // Read-only roles: exactly the RO base.
        let ro = checkout_store_mounts(&cfg, 7, false);
        assert_eq!(ro.len(), 1);
        assert!(ro[0].read_only);
    }

    #[test]
    fn check_spec_bounds_command_with_timeout() {
        let cfg = drift_repo("drifty");
        let s = check_spec(&cfg, 1, Path::new("/tmp/wt"), 0, "cargo test");
        assert_eq!(
            s.command,
            vec![
                "timeout".to_string(),
                "-k".to_string(),
                "60".to_string(),
                CHECK_TIMEOUT_SECS.to_string(),
                "bash".to_string(),
                "-c".to_string(),
                "cargo test".to_string()
            ]
        );
    }

    #[test]
    fn prepush_scan_helpers_label_files_without_leaking_values() {
        // Fixture secrets are built dynamically (PR #34 review): a
        // full-length literal in this file would self-trip the very
        // gate it tests whenever a task touches flow.rs.
        let dir = std::env::temp_dir().join(format!(
            "factory-prepush-secret-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("clean.txt"), "hello\n").unwrap();
        let secret = format!("github_pat_{}", "A".repeat(40));
        std::fs::write(dir.join("leak.txt"), format!("pat = {secret}\n")).unwrap();
        let known = "inventory-value-1234567890";
        std::fs::write(dir.join("known.txt"), format!("blob {known} blob\n")).unwrap();
        assert!(
            !scan_file_for_secrets(&dir.join("clean.txt"), &[]).unwrap(),
            "clean file: no hit"
        );
        assert!(
            scan_file_for_secrets(&dir.join("leak.txt"), &[]).unwrap(),
            "pattern-shaped PAT hits"
        );
        assert!(
            scan_file_for_secrets(&dir.join("known.txt"), &[known.to_string()]).unwrap(),
            "exact inventory value hits even without a pattern shape"
        );
        assert!(
            !scan_file_for_secrets(&dir.join("known.txt"), &[]).unwrap(),
            "same bytes without the inventory entry: no hit"
        );
        assert!(
            !scan_file_for_secrets(&dir.join("gone.txt"), &[]).unwrap(),
            "deleted file is not a finding"
        );
        // Patch pass: added-line pattern + inventory substring.
        let patch = format!("+++\n+pat = {secret}\n");
        assert!(scan_patch_for_secrets(&patch, &[]));
        assert!(scan_patch_for_secrets(
            "+++\n+blob inventory-value-1234567890\n",
            &[known.to_string()]
        ));
        assert!(!scan_patch_for_secrets("+++\n+clean\n", &[]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Seed `total` tasks in `repo`, the first `drifted` of them with a real
    /// `ScopeDriftDetected` event, so `drift_stats` answers from live rows.
    fn seed_drift(store: &Store, repo: &str, drifted: usize, total: usize) {
        for n in 0..total {
            let id = store
                .create_task(&format!("{repo} task {n}"), repo)
                .expect("create");
            to_implementing(store, id);
            if n < drifted {
                store
                    .record(
                        id,
                        &TaskEvent::ScopeDriftDetected {
                            paths: vec![format!("src/outside{n}.rs")],
                        },
                        &format!("drift-{repo}-{id}"),
                    )
                    .expect("drift");
            }
        }
    }

    #[test]
    fn the_scope_note_rides_the_implementer_prompt_at_the_registry_rate() {
        // M6 P2: the same `drift_warn_threshold` the approve voice reads,
        // through the same core predicate. At/above it the implementer is
        // told which paths are its contract; below it the prompt is what it
        // was before this milestone, byte for byte. A repo with no tasks has
        // no rate to claim, so it gets no sentence either. The phrase naming
        // the threshold distinguishes the built-in default from a declared
        // knob, so a reader is never sent to a registry line that is not
        // there.
        let (store, path) = temp_store("drift-note");
        seed_drift(&store, "drifty", 1, 2); // 0.50 ≥ the default 0.4
        seed_drift(&store, "tidy", 2, 2); // 1.00 ≥ its own declared 0.9
        seed_drift(&store, "clean", 0, 2); // 0.00 < the default 0.4
        let base = "ROLE TEXT";
        let plain = implementer_prompt(base, "h1", "PLAN BODY", "TASK", "", None, None);
        assert_eq!(
            plain, "ROLE TEXT\n\n## Approved plan (hash `h1`)\n\nPLAN BODY\n\n## Task\n\nTASK\n",
            "the no-note prompt is the pre-M6 format unchanged"
        );
        let cases: [(&str, &str); 3] = [
            (
                "drifty",
                "Across all recorded tasks in this repo, 1 of 2 drifted out of their approved scope (rate 0.50, threshold 0.40 the built-in default)",
            ),
            (
                "tidy",
                "Across all recorded tasks in this repo, 2 of 2 drifted out of their approved scope (rate 1.00, threshold 0.90 in `config/repos.toml`)",
            ),
            ("clean", ""),
        ];
        for (repo, expect) in cases {
            let cfg = drift_repo(repo);
            let drift = repo_drift(&store, repo).expect("repo has tasks, so it has a rate");
            let note = scope_discipline_note(&cfg, drift.0, drift.1);
            let prompt =
                implementer_prompt(base, "h1", "PLAN BODY", "TASK", "", note.as_deref(), None);
            if expect.is_empty() {
                assert_eq!(
                    note,
                    None,
                    "{repo} at {drift:?} under its {} must stay quiet",
                    cfg.drift_warn_threshold()
                );
                assert_eq!(
                    prompt, plain,
                    "{repo} below its threshold gets the unchanged prompt"
                );
                continue;
            }
            let note = note.unwrap_or_else(|| panic!("{repo} at {drift:?} must warn"));
            assert!(
                note.contains(expect),
                "the sentence names the measured rate and where its knob came from: {note}"
            );
            assert!(
                prompt.find("Scope discipline").expect("note present")
                    < prompt.find("## Approved plan").expect("plan block"),
                "the rule reads before the scope it governs: {prompt}"
            );
            assert!(
                prompt.starts_with("ROLE TEXT\n\n## Scope discipline"),
                "the role text keeps the head of the prompt: {prompt}"
            );
        }
        // A repo the store knows nothing about: no row, no rate, no note.
        assert!(repo_drift(&store, "unseen").is_none());
        clean(&path);
    }

    #[test]
    fn observer_pr_update_supersedes_the_pr_created_append() {
        // Finding 14 regression, at the store: a human head push during an
        // `Implementing` drive lands through the merge observer as
        // `PrUpdated` (the legal Implementing→PrOpen edge); the drive's
        // later `PrCreated` append then FAILS as an invalid transition —
        // which is exactly what used to abort the drive before
        // `finish_drive`. `pr_created_is_superseded` must agree with the
        // state machine in both directions: watch states supersede (raw
        // append rejected), the pre-PR states do not (raw append lands).
        let (store, path) = temp_store("supersede");
        let id = store.create_task("push race", "r").expect("create");
        to_implementing(&store, id);
        let head = "c".repeat(40);
        // The observer's append, under the watch's own key.
        assert!(store
            .record(
                id,
                &TaskEvent::PrUpdated {
                    head_sha: head.clone()
                },
                &format!("m3:prupd:{id}:{head}")
            )
            .expect("observer PrUpdated"));
        assert_eq!(store.project(id).expect("project").state, TaskState::PrOpen);
        // Why the guard exists: the raw PrCreated now dies as a transition.
        let err = store
            .record(
                id,
                &TaskEvent::PrCreated {
                    pr_number: 7,
                    head_sha: head.clone(),
                },
                &format!("pr:{id}:7"),
            )
            .expect_err("invalid transition from PrOpen");
        assert!(matches!(err, StoreError::Transition(_)), "{err}");
        // The guard agrees with the state machine on every watch state.
        for st in [
            TaskState::PrOpen,
            TaskState::ChecksAndReview,
            TaskState::AwaitingMerge,
        ] {
            assert!(pr_created_is_superseded(st), "{st:?} must supersede");
        }
        for st in [TaskState::Approved, TaskState::Implementing] {
            assert!(!pr_created_is_superseded(st), "{st:?} must still create");
        }
        // And in the un-raced shape the append is legal and lands fresh.
        let (fresh, fresh_path) = temp_store("supersede-fresh");
        let id2 = fresh.create_task("normal drive", "r").expect("create");
        to_implementing(&fresh, id2);
        assert!(
            fresh
                .record(
                    id2,
                    &TaskEvent::PrCreated {
                        pr_number: 8,
                        head_sha: head.clone()
                    },
                    &format!("pr:{id2}:8")
                )
                .expect("fresh append"),
            "Implementing accepts PrCreated (the normal path)"
        );
        clean(&path);
        clean(&fresh_path);
    }

    #[test]
    fn protected_gate_parks_before_any_push() {
        // Flow-level gate decision (step 5.5, pure inputs): touched paths
        // that hit a registry pattern with NO covering approved decl make
        // the gate fire — and in the drive the non-empty result RETURNS
        // `AwaitingPlanApproval` before step 6, so `factory_git::push_branch`
        // is never reached: an undeclared protected touch never has a PR.
        // (The live shape of this was factory #1: `Makefile` touched, the
        // approved plan declared nothing covering it.)
        let protected = s(&["Makefile", "deploy/**", ".github/workflows/**"]);
        let touched = s(&["src/main.rs", "deploy/docker-compose.yml"]);
        let undeclared = factory_verify::undeclared_protected(&touched, &protected, &[]);
        assert_eq!(
            undeclared,
            s(&["deploy/docker-compose.yml"]),
            "gate fires before push"
        );
        // The declaration the approval must contain to clear the SAME gate.
        assert!(
            factory_verify::undeclared_protected(&touched, &protected, &s(&["deploy/**"]))
                .is_empty()
        );
    }

    #[test]
    fn protected_delta_and_pr_body_pass_the_ci_judges_matching_rules() {
        // Finding 6 round-trip: the CI judge (`scripts/check_pr_policy.py`)
        // splits the PR body on `Protected paths:` and requires every
        // matched registry PATTERN after the marker. The daemon's delta
        // plan body and the post-approval PR body must both survive those
        // rules for a Tier-3 protected push — asserted with the same
        // matcher (factory-verify) the gate and the judge twin.
        let protected = s(&[".github/workflows/**", "deploy/**", "Makefile"]);
        let touched = s(&["deploy/docker-compose.yml", "Makefile"]);
        let patterns = factory_verify::matched_protected_patterns(&touched, &protected);
        assert_eq!(patterns, s(&["deploy/**", "Makefile"]));
        let undeclared = factory_verify::undeclared_protected(&touched, &protected, &[]);
        assert_eq!(undeclared, touched);

        // The delta plan body the human approves.
        let delta = extend_plan_md_protected("# Plan\n\nsummary\n", &undeclared, &patterns);
        let seg = delta
            .split(factory_verify::PROTECTED_DECL_MARKER)
            .nth(1)
            .expect("delta carries the marker");
        for pat in &patterns {
            assert!(
                seg.contains(pat),
                "delta must declare {pat:?} after the marker: {seg}"
            );
        }
        // The delta's decls (paths ∪ patterns) are what step 6 unions into
        // the PR body; the judge then finds every matched pattern.
        let delta_decls: Vec<String> = undeclared.iter().chain(patterns.iter()).cloned().collect();
        let docs = factory_github::task_doc_links("o", "R", "b", 1);
        let pr = pr_body(
            "Delta",
            "",
            &docs,
            "h",
            &delta_decls,
            &["g".to_string()],
            &[],
        );
        let seg = pr
            .split(factory_verify::PROTECTED_DECL_MARKER)
            .nth(1)
            .expect("PR carries the marker");
        for pat in &patterns {
            assert!(
                seg.contains(pat),
                "PR body must declare {pat:?} after the marker: {seg}"
            );
        }
        // And the old path-only language genuinely FAILED those rules:
        // `deploy/**` is not a substring of `deploy/docker-compose.yml`.
        let old_style = pr_body("P", "", &docs, "h", &undeclared, &["g".to_string()], &[]);
        let seg = old_style
            .split(factory_verify::PROTECTED_DECL_MARKER)
            .nth(1)
            .expect("marker");
        assert!(
            patterns.iter().any(|pat| !seg.contains(pat)),
            "path-only declarations must not satisfy the judge: {seg}"
        );
    }

    #[test]
    fn pr_image_asset_picks_deterministically_or_reports_absent() {
        // §9 asset scan (DiscordMod AGENT.MD §9): the deterministic
        // first-sorted pick under pr-assets/, and honest absence — the
        // drive turns `None` into `FlowError::PrImage` (no asset, no PR).
        let dir =
            std::env::temp_dir().join(format!("factory-flow-prasset-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("pr-assets/diagram")).expect("dirs");
        std::fs::create_dir_all(dir.join("pr-assets/shot")).expect("dirs");
        std::fs::write(dir.join("pr-assets/shot/b.png"), b"png-bytes").expect("png");
        std::fs::write(dir.join("pr-assets/diagram/a.svg"), b"<svg/>").expect("svg");
        std::fs::write(dir.join("pr-assets/notes.md"), b"not an image").expect("md");
        // Sorted by repo-relative path: `diagram/a.svg` before `shot/b.png`.
        let asset = pr_image_asset(&dir).expect("scan").expect("pick");
        assert_eq!(asset.repo_path, "pr-assets/diagram/a.svg");
        assert_eq!(asset.bytes, b"<svg/>");
        // No pr-assets/ at all => None.
        let empty =
            std::env::temp_dir().join(format!("factory-flow-prasset-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&empty);
        std::fs::create_dir_all(&empty).expect("dir");
        assert!(pr_image_asset(&empty).expect("scan").is_none());
        // Only other extensions => None.
        std::fs::create_dir_all(empty.join("pr-assets")).expect("dir");
        std::fs::write(empty.join("pr-assets/notes.md"), b"x").expect("md");
        assert!(pr_image_asset(&empty).expect("scan").is_none());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn budget_re_escalation_after_resume_parks_instead_of_spinning() {
        // The live M5 exit-run defect: the static `budget:{task}:{name}`
        // dedup key made the FIRST escalation consume the key forever.
        // After `factory escalate` resumed the row and the cumulative
        // usage still exceeded the cap, every later BudgetExhausted append
        // collided — no event, no state change, no log line — and the
        // task spun in `Implementing` unbounded. Keyed on the replay tail
        // (round-2 item 4), the post-resume exhaustion parks again.
        let (store, db_path) = temp_store("budget-resume");
        let id = store.create_task("budget spin", "r").expect("create");
        to_implementing(&store, id);
        escalate_budget(&store, id, "tokens", "factory-task{id}-implementer-1").expect("e1");
        assert_eq!(
            store.project(id).expect("p1").state,
            TaskState::Escalated,
            "first exhaustion parks"
        );
        store
            .record(id, &TaskEvent::EscalationResume, &format!("esc:{id}"))
            .expect("resume");
        assert_eq!(
            store.project(id).expect("p2").state,
            TaskState::Implementing,
            "resume restores the parked state"
        );
        escalate_budget(&store, id, "tokens", "factory-task{id}-implementer-2").expect("e2");
        assert_eq!(
            store.project(id).expect("p3").state,
            TaskState::Escalated,
            "re-exhaustion after resume parks again — never a silent spin"
        );
        let events = store.replay(id).expect("replay");
        assert_eq!(
            events
                .iter()
                .filter(|r| matches!(r.event, TaskEvent::BudgetExhausted { .. }))
                .count(),
            2,
            "both escalations are log facts, not swallowed collisions"
        );
        clean(&db_path);
    }

    #[test]
    fn budget_caps_disabled_usage_never_gates() {
        // Owner directive 2026-12-09: hard caps removed, usage tracked as a
        // metric only. A task whose usage blows past every old cap must
        // still gate nothing — and the usage must still be recorded (the
        // metric survives the gate's death).
        let (store, db_path) = temp_store("budget-disabled");
        let id = store.create_task("cap-free", "r").expect("create");
        to_implementing(&store, id);
        store
            .start_run(id, "factory-task{id}-implementer-1", 1, "implementer")
            .expect("start");
        store
            .finish_run(
                "factory-task{id}-implementer-1",
                RunStatusName::Completed,
                None,
                None,
                Some(50_000_000), // 10x the old Tier1 tokens cap
                Some(10_000),     // 25x the old Tier1 tool_calls cap
            )
            .expect("finish");
        assert_eq!(store.usage(id).expect("usage").tokens, 50_000_000);
        for tier in [RiskTier::Tier1, RiskTier::Tier2, RiskTier::Tier3] {
            assert!(
                budget_exhausted(&store, id, tier).expect("gate").is_none(),
                "caps disabled: {tier:?} must never gate"
            );
        }
        clean(&db_path);
    }

    #[test]
    fn any_state_budget_re_escalation_after_resume_appends_fresh() {
        // Round-1 finding 11 mirror of the test above for the `_`-state
        // arm (`Approved`: the gate refuses the launch before any
        // implementer exists, so the escalation rides
        // `AgentRunFailed { BudgetExhaustion }`). Its key used to be
        // `{usage.agent_invocations}`, which does NOT move across a
        // resume: the second escalation collided (no event, row stayed
        // `Approved`) while the packet was rewritten every tick.
        let (store, db_path) = temp_store("budget-resume-approved");
        let id = store.create_task("approved spin", "r").expect("create");
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: format!("r{id}"),
                },
                &format!("planning:{id}"),
            )
            .expect("planning");
        store
            .record(
                id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h".into(),
                    tier: RiskTier::Tier2,
                },
                &format!("plan_generated:{id}:1"),
            )
            .expect("plan");
        store
            .record(
                id,
                &TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                &format!("plan_approved:{id}:1"),
            )
            .expect("approve");
        assert_eq!(store.project(id).expect("p0").state, TaskState::Approved);
        escalate_budget(&store, id, "tokens", "factory-task{id}-implementer-1").expect("e1");
        assert_eq!(
            store.project(id).expect("p1").state,
            TaskState::Escalated,
            "the any-state route parks from Approved"
        );
        store
            .record(id, &TaskEvent::EscalationResume, &format!("esc:{id}"))
            .expect("resume");
        assert_eq!(
            store.project(id).expect("p2").state,
            TaskState::Approved,
            "resume restores Approved"
        );
        // Same run id, same cumulative invocations — the old key collided
        // here and the row spun: gate refused, event swallowed, packet
        // rewritten each tick.
        escalate_budget(&store, id, "tokens", "factory-task{id}-implementer-1").expect("e2");
        assert_eq!(
            store.project(id).expect("p3").state,
            TaskState::Escalated,
            "re-exhaustion after resume parks again from Approved"
        );
        let events = store.replay(id).expect("replay");
        assert_eq!(
            events
                .iter()
                .filter(|r| matches!(
                    &r.event,
                    TaskEvent::AgentRunFailed {
                        kind: FailureKind::BudgetExhaustion,
                        ..
                    }
                ))
                .count(),
            2,
            "both escalations are log facts, not swallowed collisions"
        );
        clean(&db_path);
    }

    /// Book one finished agent run of `role` with `tokens` usage — the
    /// `agent_runs` shape `planner_once`/`run_implementer_attempt` write.
    fn seed_run(store: &Store, id: u64, role: &str, tokens: i64) {
        let attempt = store.next_attempt(id, role).expect("attempt");
        let run_id = format!("factory-task{id}-{role}-{attempt}");
        store.start_run(id, &run_id, attempt, role).expect("start");
        store
            .finish_run(
                &run_id,
                RunStatusName::Completed,
                None,
                None,
                Some(tokens),
                Some(1),
            )
            .expect("finish");
    }

    /// Lay out a temp modulation tree (one pinned profile) and return its
    /// dir — the `profile_dir` a `ModulationCfg` points at.
    fn temp_modulation_tree(tag: &str, profile: serde_json::Value) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "factory-mod-flow-{tag}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("profiles")).expect("mkdir profiles");
        let content = serde_json::to_string_pretty(&profile).expect("serialize profile");
        std::fs::write(dir.join("profiles").join("test.json"), &content).expect("write profile");
        let hash = factory_modulation::sha256_hex(content.as_bytes());
        std::fs::write(
            dir.join("lock.toml"),
            format!("[profiles]\n\"test.json\" = \"{hash}\"\n"),
        )
        .expect("write lock");
        dir
    }

    fn count_modulation_events(store: &Store, id: u64) -> usize {
        store
            .replay(id)
            .expect("replay")
            .iter()
            .filter(|r| matches!(&r.event, TaskEvent::ModulationResolved { .. }))
            .count()
    }

    #[test]
    fn resolve_modulation_records_the_shadow_resolution_and_injects_nothing() {
        // The P1 shadow contract: a matching profile is resolved, recorded
        // as a `ModulationResolved` observation with `injected: false`, and
        // the rendered block is returned but NEVER injected (P1 has no
        // injection path — the caller ignores the return).
        let (store, db_path) = temp_store("mod-resolved");
        let id = store.create_task("mod", "r").expect("create");
        let tree = temp_modulation_tree(
            "resolved",
            serde_json::json!({
                "schema": "factory-modulation-profile/v1",
                "profile_id": "test-profile",
                "version": 1,
                "match": { "roles": ["implementer"], "models": [] },
                "sections": [{ "id": "evidence-contract", "roles": [], "text": "name your checks" }],
                "provenance": { "source": "test" }
            }),
        );
        let mut cfg = drift_repo("drifty");
        cfg.modulation = Some(factory_core::repo::ModulationCfg {
            enabled: true,
            shadow: true,
            profile_dir: tree.clone(),
        });
        let rec = Recorder::new(store.clone(), id);
        let run_id = format!("factory-task{id}-implementer-1");

        let block = resolve_modulation(&cfg, "implementer", &run_id, &rec)
            .expect("a matching profile is not a hard failure");
        assert!(block.is_some(), "the matching profile renders a block");

        // The resolution was recorded, shadow-style.
        assert_eq!(count_modulation_events(&store, id), 1);
        let events = store.replay(id).expect("replay");
        let resolved = events
            .iter()
            .find(|r| matches!(&r.event, TaskEvent::ModulationResolved { .. }))
            .expect("resolution event");
        match &resolved.event {
            TaskEvent::ModulationResolved {
                profile_id,
                sections,
                injected,
                run_id: recorded_run,
                ..
            } => {
                assert_eq!(profile_id, "test-profile");
                assert_eq!(sections, &vec!["evidence-contract".to_string()]);
                assert!(!injected, "P1 shadow records, never injects");
                assert_eq!(recorded_run, &run_id);
            }
            _ => unreachable!(),
        }
        clean(&db_path);
        let _ = std::fs::remove_dir_all(&tree);
    }

    #[test]
    fn resolve_modulation_is_dark_when_disabled_or_unmatched() {
        // Every dark path records NOTHING and returns None: no table,
        // `enabled = false`, or a role the profile does not match. The
        // launch stays byte-identical across all of them.
        let (store, db_path) = temp_store("mod-dark");
        let id = store.create_task("mod", "r").expect("create");
        let tree = temp_modulation_tree(
            "dark",
            serde_json::json!({
                "schema": "factory-modulation-profile/v1",
                "profile_id": "test-profile",
                "version": 1,
                "match": { "roles": ["implementer"], "models": [] },
                "sections": [],
                "provenance": { "source": "test" }
            }),
        );
        let run_id = format!("factory-task{id}-implementer-1");
        let rec = Recorder::new(store.clone(), id);

        // Dark: no modulation table at all.
        let mut cfg = drift_repo("drifty");
        cfg.modulation = None;
        assert!(resolve_modulation(&cfg, "implementer", &run_id, &rec)
            .unwrap()
            .is_none());

        // Dark: table present but not enabled.
        cfg.modulation = Some(factory_core::repo::ModulationCfg {
            enabled: false,
            shadow: true,
            profile_dir: tree.clone(),
        });
        assert!(resolve_modulation(&cfg, "implementer", &run_id, &rec)
            .unwrap()
            .is_none());

        // Enabled, but the role does not match (profile is implementer-only).
        cfg.modulation = Some(factory_core::repo::ModulationCfg {
            enabled: true,
            shadow: true,
            profile_dir: tree.clone(),
        });
        assert!(resolve_modulation(&cfg, "planner", &run_id, &rec)
            .unwrap()
            .is_none());

        // A broken tree (load failure) is best-effort: None, never a panic.
        cfg.modulation = Some(factory_core::repo::ModulationCfg {
            enabled: true,
            shadow: true,
            profile_dir: std::path::Path::new("/nonexistent/modulation/tree").to_path_buf(),
        });
        assert!(resolve_modulation(&cfg, "implementer", &run_id, &rec)
            .unwrap()
            .is_none());

        assert_eq!(
            count_modulation_events(&store, id),
            0,
            "dark paths record nothing"
        );
        clean(&db_path);
        let _ = std::fs::remove_dir_all(&tree);
    }

    #[test]
    fn spend_gate_parks_large_spend_without_results() {
        // The results-based spend gate (12A §10, gap P1.2): spend at/over
        // the tier's large-spend threshold with no PR open fires; below
        // it or with a PR open, it never does.
        let (store, db_path) = temp_store("results-gate");
        let id = store.create_task("spend gate", "r").expect("create");
        to_implementing(&store, id);

        // Below the Tier-1 threshold (5M): nothing.
        seed_run(&store, id, "implementer", 4_999_999);
        assert_eq!(
            spend_gate(&store, id, RiskTier::Tier1).expect("gate"),
            None,
            "below threshold never gates"
        );

        // Exactly AT the threshold: >= semantics — the gate fires.
        seed_run(&store, id, "implementer", 1);
        assert_eq!(store.usage(id).expect("usage").tokens, 5_000_000);
        assert_eq!(
            spend_gate(&store, id, RiskTier::Tier1).expect("gate"),
            Some("spend_without_results"),
            "at threshold with no PR fires"
        );
        // The other tiers keep their own thresholds: the same 5M spend
        // is below Tier-2 (10M) and Tier-3 (20M).
        assert_eq!(spend_gate(&store, id, RiskTier::Tier2).expect("gate"), None);
        assert_eq!(spend_gate(&store, id, RiskTier::Tier3).expect("gate"), None);

        // Planner tokens count toward the gate (the accounting-to-
        // enforcement tie, 7b0fc69): a task whose ONLY over-threshold
        // spend is role-"planner" runs trips it.
        let pid = store.create_task("planner spend", "r").expect("create2");
        to_implementing(&store, pid);
        seed_run(&store, pid, "planner", 5_000_000);
        assert_eq!(
            spend_gate(&store, pid, RiskTier::Tier1).expect("gate"),
            Some("spend_without_results"),
            "planner-role tokens count toward the gate"
        );

        // A PR open passes at ANY spend — the task-23 done-task shape
        // (result exists) is never gated.
        store
            .record(
                id,
                &TaskEvent::PrCreated {
                    pr_number: 7,
                    head_sha: "abc123".into(),
                },
                &format!("pr:{id}"),
            )
            .expect("pr");
        assert!(store.latest_head(id).expect("head").is_some());
        assert_eq!(
            spend_gate(&store, id, RiskTier::Tier1).expect("gate"),
            None,
            "PR open = result exists: never gated, any spend"
        );
        clean(&db_path);
    }

    #[test]
    fn results_gate_escalation_parks_resumes_and_reparks() {
        // Mirror of `budget_re_escalation_after_resume_parks_instead_of_
        // spinning` for the results gate: gate fires -> escalate -> park
        // with the packet; resume restores; re-gate parks again (two
        // fresh tail-keyed events, no swallowed collision).
        let (store, db_path) = temp_store("results-gate-esc");
        let id = store.create_task("results gate", "r").expect("create");
        to_implementing(&store, id);
        seed_run(&store, id, "planner", 5_000_000);
        assert_eq!(
            spend_gate(&store, id, RiskTier::Tier1).expect("gate"),
            Some("spend_without_results")
        );

        let run_id = format!("factory-task{id}-implementer-1");
        escalate_results_gate(&store, id, RiskTier::Tier1, &run_id).expect("e1");
        assert_eq!(
            store.project(id).expect("p1").state,
            TaskState::Escalated,
            "the gate parks the task"
        );
        let events = store.replay(id).expect("replay");
        let parks: Vec<_> = events
            .iter()
            .filter(|r| {
                matches!(
                    &r.event,
                    TaskEvent::Escalated {
                        reason: EscalationReason::ResultsGate
                    }
                )
            })
            .collect();
        assert_eq!(parks.len(), 1, "one park event");
        assert!(
            parks[0]
                .dedup_key
                .starts_with(&format!("results_gate:{id}:")),
            "tail-keyed dedup: {}",
            parks[0].dedup_key
        );
        let packets = store.escalations_for(id).expect("packets");
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].0, "results_gate", "escalations row reason");
        let threshold = factory_core::budget::large_spend_tokens(RiskTier::Tier1);
        assert!(
            packets[0].1.contains("5000000") && packets[0].1.contains(&threshold.to_string()),
            "packet states tokens spent and threshold: {}",
            packets[0].1
        );
        assert!(
            packets[0].1.contains("no PR open"),
            "packet states the missing result: {}",
            packets[0].1
        );

        store
            .record(id, &TaskEvent::EscalationResume, &format!("esc:{id}"))
            .expect("resume");
        assert_eq!(
            store.project(id).expect("p2").state,
            TaskState::Implementing,
            "resume restores the parked state"
        );
        escalate_results_gate(&store, id, RiskTier::Tier1, &run_id).expect("e2");
        assert_eq!(
            store.project(id).expect("p3").state,
            TaskState::Escalated,
            "re-gate after resume parks again — never a silent spin"
        );
        let events = store.replay(id).expect("replay2");
        assert_eq!(
            events
                .iter()
                .filter(|r| matches!(
                    &r.event,
                    TaskEvent::Escalated {
                        reason: EscalationReason::ResultsGate
                    }
                ))
                .count(),
            2,
            "both escalations are log facts, not swallowed collisions"
        );
        clean(&db_path);
    }

    #[test]
    fn plan_title_is_one_line_never_a_paragraph() {
        // The human fix: a chatty planner's first prose line used to
        // become the whole PR title.
        let chatty = "This task implements a dark-mode toggle by extending the existing theme \
                      infrastructure in the settings panel, including new CSS custom properties, \
                      a persistence layer in local storage, and a respect-for-system-preference \
                      media query fallback.";
        let body = assemble_plan_md(
            "Add the dark-mode toggle",
            chatty,
            &s(&["src/**"]),
            &[],
            &s(&["green"]),
            &[],
            &[],
            &[],
        );
        assert_eq!(plan_title(&body), "Add the dark-mode toggle");
        // No title heading at all (legacy `# Plan` body): first prose
        // line, truncated at the cap.
        let legacy = format!("# Plan\n\n{chatty}\n");
        let lt = plan_title(&legacy);
        assert!(lt.chars().count() <= 73, "{lt}"); // 72 + the ellipsis
        assert!(lt.ends_with('…'), "{lt}");
        // A heading-shaped verdict title is normalized, not shipped raw.
        assert_eq!(
            plan_title_from_summary("whatever", Some("## Add the thing")),
            "Add the thing"
        );
        // Empty/whitespace verdict title falls back to the summary's
        // first prose line.
        assert_eq!(
            plan_title_from_summary("Ship it\n\nmore", Some("   ")),
            "Ship it"
        );
        // Over-long verdict titles truncate at the last space.
        let long = "word ".repeat(40);
        let tt = plan_title_from_summary("x", Some(long.trim_end()));
        assert!(tt.chars().count() <= 73 && tt.ends_with('…'), "{tt}");
        assert!(!tt.contains("  "), "{tt}");
    }

    #[test]
    fn summary_line_is_one_bound_line() {
        let mut v = ImplementerVerdict {
            status: "done".into(),
            summary: Some("Built it.\n\nWith details.".into()),
            evidence: None,
            risk: None,
            how_to_revert: None,
            visuals: None,
            checks_run: None,
        };
        assert_eq!(summary_line(&v), "Built it. With details.");
        v.summary = None;
        assert_eq!(summary_line(&v), "");
        v.summary = Some("word ".repeat(100));
        let sl = summary_line(&v);
        assert!(sl.chars().count() <= 241 && sl.ends_with('…'), "{sl}");
    }

    #[test]
    fn record_docs_carry_the_approved_words_and_evidence() {
        let dir = std::env::temp_dir().join(format!("factory-flow-{}-docs", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("tmp");
        let plan_body = assemble_plan_md(
            "T",
            "the summary",
            &s(&["src/**"]),
            &[],
            &s(&["green"]),
            &[],
            &[],
            &[],
        );
        let plan = PlanRow {
            id: 1,
            hash: "deadbeef".into(),
            body: plan_body.clone(),
            tier: "tier1".into(),
            scope_paths: s(&["src/**"]),
            protected_path_decls: vec![],
        };
        let verdict = ImplementerVerdict {
            status: "done".into(),
            summary: Some("built it".into()),
            evidence: Some("cargo test: 42 passed".into()),
            risk: Some("none".into()),
            how_to_revert: Some("git revert".into()),
            visuals: None,
            checks_run: None,
        };
        let visuals = vec![PrVisual::Mermaid {
            source: "graph TD; A-->B".into(),
        }];
        write_record_docs(&dir, 1, &plan, RiskTier::Tier1, &verdict, &visuals).expect("docs");
        let plan_md =
            std::fs::read_to_string(dir.join("docs/factory/task-1/plan.md")).expect("plan.md");
        // The approved words ride VERBATIM (the hash binds them).
        assert!(plan_md.contains(&plan_body));
        assert!(plan_md.contains("plan-hash deadbeef"));
        let evidence_md = std::fs::read_to_string(dir.join("docs/factory/task-1/evidence.md"))
            .expect("evidence.md");
        assert!(evidence_md.contains("cargo test: 42 passed"));
        assert!(evidence_md.contains("## Risk"));
        assert!(evidence_md.contains("## How to revert"));
        assert!(evidence_md.contains("```mermaid\ngraph TD; A-->B\n```"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_visuals_trusts_the_worktree_not_the_claim() {
        let dir = std::env::temp_dir().join(format!("factory-flow-{}-vis", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let imgs = dir.join("docs/factory/task-1/images");
        std::fs::create_dir_all(&imgs).expect("tmp");
        std::fs::write(imgs.join("shot.png"), b"png").expect("image");
        let claims = vec![
            VisualEvidence {
                kind: "mermaid".into(),
                source: Some("graph TD; A-->B".into()),
                path: None,
                caption: None,
            },
            VisualEvidence {
                kind: "image".into(),
                source: None,
                path: Some("docs/factory/task-1/images/shot.png".into()),
                caption: Some("UI".into()),
            },
            // outside the task images dir
            VisualEvidence {
                kind: "image".into(),
                source: None,
                path: Some("images/elsewhere.png".into()),
                caption: None,
            },
            // inside the dir but absent from the worktree
            VisualEvidence {
                kind: "image".into(),
                source: None,
                path: Some("docs/factory/task-1/images/ghost.png".into()),
                caption: None,
            },
            // mermaid without source
            VisualEvidence {
                kind: "mermaid".into(),
                source: None,
                path: None,
                caption: None,
            },
            // unknown kind
            VisualEvidence {
                kind: "video".into(),
                source: None,
                path: None,
                caption: None,
            },
        ];
        let mut sink: Vec<u8> = Vec::new();
        let visuals = collect_visuals(&dir, 1, "o", "R", &claims, &mut sink);
        assert_eq!(visuals.len(), 2, "{visuals:?}");
        assert!(matches!(
            &visuals[0],
            PrVisual::Mermaid { source } if source == "graph TD; A-->B"
        ));
        match &visuals[1] {
            PrVisual::Image { url, caption } => {
                assert_eq!(
                    url,
                    "https://github.com/o/R/raw/factory/task-1/docs/factory/task-1/images/shot.png"
                );
                assert_eq!(caption.as_deref(), Some("UI"));
            }
            other => panic!("expected image, got {other:?}"),
        }
        // Every invalid claim dropped WITH a warning — silently dropped
        // claims are how an agent's picture silently never renders.
        let log = String::from_utf8(sink).expect("log");
        assert_eq!(log.matches("dropping visual").count(), 4, "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_docs_are_never_scope_drift() {
        let touched = s(&[
            "docs/factory/task-1/plan.md",
            "docs/factory/task-1/evidence.md",
            "src/lib.rs",
        ]);
        let scope = s(&["src/**"]);
        // Without the exemption the record docs WOULD be drift.
        assert_eq!(
            scope_drift(&scope, &touched),
            s(&[
                "docs/factory/task-1/plan.md",
                "docs/factory/task-1/evidence.md"
            ])
        );
        // With the constant exemption they are factory metadata, never
        // drift — and the exemption is a constant, not planner input.
        let mut scoped = scope.clone();
        scoped.push(factory_github::RECORD_DOCS_SCOPE.to_string());
        assert_eq!(scope_drift(&scoped, &touched), Vec::<String>::new());
    }

    #[test]
    fn agent_mounts_stage_configs_and_carry_scratch_and_memory() {
        // Issue #38: the omp config files no longer bind-mount — a
        // cap-dropped root cannot read the 600 host originals — they
        // stage into the per-task scratch as owner-mode 0600 copies the
        // container reads as file owner. The mount shape shrinks to the
        // scratch + the shared memory root. Fixtures ride env overrides
        // (600-mode sources — the exact shape that broke the bind), so
        // the test never touches the host config and works on CI, where
        // /home/factory does not exist.
        use std::os::unix::fs::PermissionsExt;
        let _guard = MOUNTS_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir =
            std::env::temp_dir().join(format!("factory-flow-{}-agentmounts", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cfg_src = dir.join("cfg-src.yml");
        let models_src = dir.join("models-src.yml");
        std::fs::write(&cfg_src, "providers: fixture\n").expect("cfg");
        std::fs::write(&models_src, "models: fixture\n").expect("models");
        std::fs::set_permissions(&cfg_src, std::fs::Permissions::from_mode(0o600))
            .expect("cfg mode");
        std::fs::set_permissions(&models_src, std::fs::Permissions::from_mode(0o600))
            .expect("models mode");
        std::env::set_var("FACTORY_OMP_CONFIG", &cfg_src);
        std::env::set_var("FACTORY_OMP_MODELS", &models_src);
        // The memories root defaults to the HOST path
        // (/home/factory/.omp/agent/memories) and `agent_mounts`
        // create_dir_all's it — only a root process can create that
        // chain, so the non-root gate container (Makefile CARGO runs as
        // the host user) failed here. Override to the temp fixture: the
        // test's own contract is "works on CI, where /home/factory does
        // not exist".
        std::env::set_var("FACTORY_OMP_MEMORIES", dir.join("memories"));
        let traces = dir.join("traces");
        let mounts = agent_mounts(&traces, 99).expect("mounts");
        let shape: Vec<(String, bool)> = mounts
            .iter()
            .map(|m| (m.container.to_string_lossy().into_owned(), m.read_only))
            .collect();
        assert_eq!(
            shape,
            vec![("/agent".into(), false), ("/agent/memories".into(), false)],
            "the config binds are gone — staging replaced them"
        );
        // The staged copies: present, owner-mode 0600, byte-identical to
        // the (600-mode) sources.
        let scratch = traces.parent().expect("parent").join("omp-state/task-99");
        assert!(scratch.is_dir(), "scratch dir exists");
        for (name, src) in [("config.yml", &cfg_src), ("models.yml", &models_src)] {
            let staged = scratch.join(name);
            let meta = std::fs::metadata(&staged).unwrap_or_else(|e| panic!("staged {name}: {e}"));
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o600,
                "staged {name} is owner-only"
            );
            assert_eq!(
                std::fs::read(&staged).expect("read staged"),
                std::fs::read(src).expect("read src"),
                "staged {name} is byte-identical"
            );
        }
        // The rw bind sources pre-exist on the host side: the scratch dir
        // and the on-demand-created memory root.
        assert!(omp_memories_dir().expect("memories dir").is_dir());
        std::env::remove_var("FACTORY_OMP_CONFIG");
        std::env::remove_var("FACTORY_OMP_MODELS");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `FACTORY_OMP_STATE_DIR` decouples the per-task scratch (omp's
    /// `agent.db` lives here — hot random I/O) from the traces directory
    /// (append-only, cold-storage-friendly): compose points
    /// `FACTORY_TRACES_DIR` at /mnt/coldStorage and pins the scratch to
    /// the fast disk. The override must win over the historical
    /// `traces_dir/../omp-state` derivation; unset keeps it (the
    /// derivation the test above pins).
    #[test]
    fn agent_scratch_follows_omp_state_dir_override() {
        let _guard = MOUNTS_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir =
            std::env::temp_dir().join(format!("factory-flow-{}-scratchenv", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cfg_src = dir.join("cfg-src.yml");
        let models_src = dir.join("models-src.yml");
        std::fs::write(&cfg_src, "providers: fixture\n").expect("cfg");
        std::fs::write(&models_src, "models: fixture\n").expect("models");
        std::env::set_var("FACTORY_OMP_CONFIG", &cfg_src);
        std::env::set_var("FACTORY_OMP_MODELS", &models_src);
        std::env::set_var("FACTORY_OMP_MEMORIES", dir.join("memories"));
        std::env::set_var("FACTORY_MCP_JSON", dir.join("absent-mcp.json"));
        let state = dir.join("state");
        std::env::set_var("FACTORY_OMP_STATE_DIR", &state);
        let traces = dir.join("traces");
        let mounts = agent_mounts(&traces, 7).expect("mounts");
        // The scratch rides the override — NOT traces_dir/../omp-state.
        let scratch = state.join("task-7");
        assert!(
            scratch.is_dir(),
            "scratch exists under FACTORY_OMP_STATE_DIR"
        );
        assert!(
            !dir.join("omp-state").exists(),
            "the historical derivation is bypassed"
        );
        assert!(
            scratch.join("config.yml").is_file(),
            "configs stage into it"
        );
        let agent = mounts
            .iter()
            .find(|m| m.container.to_string_lossy() == "/agent")
            .expect("agent mount");
        assert_eq!(
            agent.host, scratch,
            "the /agent mount IS the override scratch"
        );
        std::env::remove_var("FACTORY_OMP_CONFIG");
        std::env::remove_var("FACTORY_OMP_MODELS");
        std::env::remove_var("FACTORY_OMP_MEMORIES");
        std::env::remove_var("FACTORY_MCP_JSON");
        std::env::remove_var("FACTORY_OMP_STATE_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_omp_config_fails_the_launch_on_a_missing_source() {
        // The old bind shape turned a missing host config into docker
        // fabricating a directory at the mount target — a confusing
        // in-container error. Staging fails HERE, at the daemon, with the
        // source path in the message.
        let dir =
            std::env::temp_dir().join(format!("factory-flow-{}-stagefail", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let err = stage_omp_config(&dir.join("nope.yml"), &dir, "config.yml")
            .expect_err("missing source must fail");
        let msg = err.to_string();
        assert!(msg.contains("nope.yml"), "message names the source: {msg}");
        assert!(msg.contains("config.yml"), "message names the stage: {msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn planner_and_implementer_launches_carry_the_registry_model_chain() {
        // Gap P1.1: the launch builders resolve the failover chain from
        // the registry `[repos.models]` table — planner and implementer
        // each take their OWN role's chain (primary first, repo-wide
        // fallback appended); a repo without the table carries the empty
        // vec (host default, no `--model` flag), byte-identical to today.
        let _guard = MOUNTS_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir =
            std::env::temp_dir().join(format!("factory-flow-{}-modelchain", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        stage_omp_config_fixtures(&dir);
        let traces = dir.join("traces");
        let worktree = std::path::Path::new("/worktrees/chainrepo/7");

        // With the table: each role's launch carries its own chain.
        let with = format!(
            "{MODEL_CHAIN_REGISTRY}\n[repos.models]\nplanner = \"m-plan\"\nimplementer = \"m-impl\"\nfallback = [\"m-fb\"]\n"
        );
        let repos = factory_core::repo::parse_registry(&with).expect("registry parses");
        let cfg = factory_core::repo::find(&repos, "chainrepo").expect("entry");
        let planner = planner_launch(cfg, &traces, 7, 1, None).expect("planner launch");
        assert_eq!(
            planner.models,
            vec!["m-plan".to_string(), "m-fb".to_string()],
            "the planner chain is its primary + the repo fallback"
        );
        let implementer =
            implementer_launch(cfg, None, &traces, 7, worktree, 1).expect("implementer launch");
        assert_eq!(
            implementer.models,
            vec!["m-impl".to_string(), "m-fb".to_string()],
            "the implementer chain resolves independently of the planner's"
        );

        // Without the table: the empty vec — host default, no --model.
        let repos =
            factory_core::repo::parse_registry(MODEL_CHAIN_REGISTRY).expect("registry parses");
        let cfg = factory_core::repo::find(&repos, "chainrepo").expect("entry");
        let planner = planner_launch(cfg, &traces, 7, 1, None).expect("planner launch");
        assert!(planner.models.is_empty());
        let implementer =
            implementer_launch(cfg, None, &traces, 7, worktree, 1).expect("implementer launch");
        assert!(implementer.models.is_empty());

        std::env::remove_var("FACTORY_OMP_CONFIG");
        std::env::remove_var("FACTORY_OMP_MODELS");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trilium_only_mcp_json_keeps_only_the_trilium_entry() {
        // The host mcp.json carries the GitHub PAT next to trilium; the
        // staged slice must contain ONLY the trilium server (11A §5) —
        // and degrade to None (no Trilium tools) on any other shape.
        let host = r#"{"mcpServers":{"github":{"command":"x","env":{"GITHUB_PERSONAL_ACCESS_TOKEN":"ghp_secret"}},"trilium":{"type":"http","url":"http://192.168.0.172:8080/mcp","headers":{"Authorization":"tok123"}}}}"#;
        let staged = trilium_only_mcp_json(host).expect("staged");
        assert!(staged.contains("trilium"), "{staged}");
        assert!(staged.contains("tok123"), "{staged}");
        assert!(!staged.contains("github"), "{staged}");
        assert!(!staged.contains("ghp_secret"), "{staged}");
        assert_eq!(trilium_only_mcp_json("{}"), None);
        assert_eq!(trilium_only_mcp_json("not json"), None);
        assert_eq!(
            trilium_only_mcp_json(r#"{"mcpServers":{"github":{}}}"#),
            None
        );
    }

    // ---- 15A §5.2 PR-confirm (fire condition + completeness re-check) ----

    fn rec_ev(seq: i64, event: TaskEvent) -> Recorded {
        Recorded {
            seq,
            task_id: 1,
            dedup_key: format!("test:{seq}"),
            at: chrono::Utc::now(),
            event,
        }
    }

    #[test]
    fn pr_confirm_fires_only_when_newer_than_the_last_pr_event() {
        use TaskEvent::*;
        let confirm = || PrOpenConfirmed {
            actor: "discord:1".into(),
        };
        let pr_created = || PrCreated {
            pr_number: 1,
            head_sha: "abc".into(),
        };
        let pr_updated = || PrUpdated {
            head_sha: "abc".into(),
        };
        // No confirm: never fires.
        assert!(!pr_confirm_pending(&[]));
        assert!(!pr_confirm_pending(&[rec_ev(1, pr_created())]));
        // Confirm with no PR event at all (the ResultsGate-park shape):
        // the result is missing — the confirm is the fire.
        assert!(pr_confirm_pending(&[rec_ev(1, confirm())]));
        // Confirm newer than the last PrCreated/PrUpdated: fires.
        assert!(pr_confirm_pending(&[
            rec_ev(1, pr_created()),
            rec_ev(2, confirm()),
        ]));
        // Consumed: PrCreated AFTER the confirm makes the condition false
        // forever — the drive never re-fires on the confirm the PR ate.
        assert!(!pr_confirm_pending(&[
            rec_ev(1, confirm()),
            rec_ev(2, pr_created()),
        ]));
        // Same for PrUpdated (a push after the confirm supersedes it).
        assert!(!pr_confirm_pending(&[
            rec_ev(1, confirm()),
            rec_ev(2, pr_updated()),
        ]));
        // A SECOND confirm after the PR event fires again (a fresh human
        // act on a fresh missing result).
        assert!(pr_confirm_pending(&[
            rec_ev(1, confirm()),
            rec_ev(2, pr_created()),
            rec_ev(3, confirm()),
        ]));
    }

    /// The confirm re-check fixture: bare remote + seeded clone + the
    /// task's linked worktree (the factory-git test discipline — the four
    /// read-only checks run against real git, through the daemon's own
    /// hardened invocations).
    fn confirm_fixture(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root =
            std::env::temp_dir().join(format!("factory-flow-confirm-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            factory_git::git_workdir(dir, args)
                .unwrap_or_else(|e| panic!("git {} failed: {e}", args.join(" ")))
        };
        let remote = root.join("remote");
        std::fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "--bare", "--initial-branch=master"]);
        let seed = root.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "--initial-branch=master"]);
        git(&seed, &["config", "user.name", "Factory Test"]);
        git(&seed, &["config", "user.email", "factory-test@localhost"]);
        std::fs::write(seed.join("README.md"), "seed\n").unwrap();
        git(&seed, &["add", "-A"]);
        git(&seed, &["commit", "-m", "seed"]);
        git(&seed, &["push", remote.to_str().unwrap(), "master"]);
        let co = root.join("repo");
        git(&root, &["clone", remote.to_str().unwrap(), "repo"]);
        // Clones don't inherit the seed's local identity; worktrees share
        // the checkout's config, so set it there (the daemon image does
        // the same).
        git(&co, &["config", "user.name", "Factory Test"]);
        git(&co, &["config", "user.email", "factory-test@localhost"]);
        let wt =
            factory_git::create_worktree(&co, &root.join("worktrees"), "testrepo", 7, "master")
                .expect("worktree");
        (root, co, wt)
    }

    #[test]
    fn confirm_recheck_complete_tree_and_dirty_refusal() {
        // Complete: a commit + a §9 asset on the branch, clean tree.
        let (root, co, wt) = confirm_fixture("complete");
        std::fs::create_dir_all(wt.join("pr-assets")).unwrap();
        std::fs::write(wt.join("pr-assets/result.svg"), "<svg/>").unwrap();
        std::fs::write(wt.join("feature.rs"), "fn main() {}\n").unwrap();
        factory_git::commit_all(&wt, "work").unwrap();
        match confirm_recheck(&wt, &co, "master", 7).expect("recheck") {
            ConfirmCheck::Complete { head } => {
                assert_eq!(head, factory_git::head_sha(&wt).expect("head"));
            }
            other => panic!("expected complete: {other:?}"),
        }
        // Dirty tree: uncommitted work refuses — retry-eligible, nothing
        // consumed.
        std::fs::write(wt.join("loose.txt"), "dirty\n").unwrap();
        assert!(matches!(
            confirm_recheck(&wt, &co, "master", 7).expect("recheck"),
            ConfirmCheck::Refused(ConfirmRefusal::DirtyTree)
        ));
        // Cleaned up: the same branch passes again (the refusal never
        // poisoned the confirm).
        std::fs::remove_file(wt.join("loose.txt")).unwrap();
        assert!(matches!(
            confirm_recheck(&wt, &co, "master", 7).expect("recheck"),
            ConfirmCheck::Complete { .. }
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn confirm_recheck_empty_diff_and_missing_visual_refuse() {
        // Empty diff: the branch carries no commits ahead of the base.
        let (root, co, wt) = confirm_fixture("empty");
        assert!(matches!(
            confirm_recheck(&wt, &co, "master", 7).expect("recheck"),
            ConfirmCheck::Refused(ConfirmRefusal::NoCommits)
        ));
        // No visual: a committed change without a pr-assets .png/.svg —
        // the create_pr §9 gate would hard-fail, so refuse here instead.
        std::fs::write(wt.join("feature.rs"), "fn main() {}\n").unwrap();
        factory_git::commit_all(&wt, "work").unwrap();
        assert!(matches!(
            confirm_recheck(&wt, &co, "master", 7).expect("recheck"),
            ConfirmCheck::Refused(ConfirmRefusal::NoVisual)
        ));
        // A non-image file under pr-assets/ is not the §9 visual.
        std::fs::create_dir_all(wt.join("pr-assets")).unwrap();
        std::fs::write(wt.join("pr-assets/notes.txt"), "notes\n").unwrap();
        factory_git::commit_all(&wt, "work2").unwrap();
        assert!(matches!(
            confirm_recheck(&wt, &co, "master", 7).expect("recheck"),
            ConfirmCheck::Refused(ConfirmRefusal::NoVisual)
        ));
        // The committed png: complete.
        std::fs::write(wt.join("pr-assets/result.png"), "png").unwrap();
        factory_git::commit_all(&wt, "work3").unwrap();
        assert!(matches!(
            confirm_recheck(&wt, &co, "master", 7).expect("recheck"),
            ConfirmCheck::Complete { .. }
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn confirm_recheck_no_head_refuses() {
        // An unborn HEAD (a repo with no commits at all): the verify
        // fails — a named refusal, never an error.
        let root = std::env::temp_dir().join(format!(
            "factory-flow-confirm-nohead-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        factory_git::git_workdir(&root, &["init", "--initial-branch=master"]).expect("init");
        assert!(matches!(
            confirm_recheck(&root, &root, "master", 7).expect("recheck"),
            ConfirmCheck::Refused(ConfirmRefusal::NoHead)
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn confirm_is_consumed_by_the_pr_it_produced() {
        // The ResultsGate-park shape end to end at the event level: the
        // park, the human confirm (returning the row to its frozen
        // state), and the PR's own append consuming the confirm — after
        // PrCreated the fire condition is false forever (the drive never
        // re-fires on an eaten confirm).
        let (store, db_path) = temp_store("confirm-consumed");
        let id = store.create_task("confirmed push", "r").expect("create");
        to_implementing(&store, id);
        store
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: EscalationReason::ResultsGate,
                },
                &format!("results_gate:{id}:1"),
            )
            .expect("park");
        assert_eq!(
            store.project(id).expect("proj").state,
            TaskState::Escalated,
            "the park lands before any confirm exists"
        );
        assert!(
            !pr_confirm_pending(&store.replay(id).expect("replay")),
            "no confirm yet: the drive takes the normal path"
        );
        store
            .record(
                id,
                &TaskEvent::PrOpenConfirmed {
                    actor: "cli:tester".into(),
                },
                &format!("open_pr:{id}:2026-12-18T00:00:00Z"),
            )
            .expect("confirm");
        let parked = store.project(id).expect("proj");
        assert_eq!(parked.state, TaskState::Implementing);
        assert!(pr_confirm_pending(&store.replay(id).expect("replay")));
        // The PR the confirm produced: consumed.
        store
            .record(
                id,
                &TaskEvent::PrCreated {
                    pr_number: 7,
                    head_sha: "abc".into(),
                },
                &format!("pr:{id}:7"),
            )
            .expect("pr");
        assert_eq!(store.project(id).expect("proj").state, TaskState::PrOpen);
        assert!(
            !pr_confirm_pending(&store.replay(id).expect("replay")),
            "PrCreated consumes the confirm: the fire condition is false forever"
        );
        clean(&db_path);
    }

    #[test]
    fn confirm_bypasses_the_spend_gate_by_construction_not_by_weakening() {
        // The gate itself is unchanged: over-threshold spend with no PR
        // still fires (the `spend_gate` pin). The confirm does not touch
        // the gate — it skips the dispatch the gate guards: the fire
        // condition is decided BEFORE `run_implementer_attempt`, the
        // gate's only caller, so the confirm path never reaches it.
        let (store, db_path) = temp_store("confirm-spend");
        let id = store
            .create_task("confirmed despite spend", "r")
            .expect("create");
        to_implementing(&store, id);
        seed_run(&store, id, "implementer", 5_000_000);
        store
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: EscalationReason::ResultsGate,
                },
                &format!("results_gate:{id}:1"),
            )
            .expect("park");
        // The gate still fires on this row ...
        assert_eq!(
            spend_gate(&store, id, RiskTier::Tier1).expect("gate"),
            Some("spend_without_results")
        );
        // ... and the human confirm makes the fire condition true: the
        // drive takes the confirm path (no dispatch), so the gate never
        // re-fires on the confirmed push.
        store
            .record(
                id,
                &TaskEvent::PrOpenConfirmed {
                    actor: "discord:1".into(),
                },
                &format!("open_pr:{id}:r"),
            )
            .expect("confirm");
        assert!(pr_confirm_pending(&store.replay(id).expect("replay")));
        clean(&db_path);
    }

    #[test]
    fn confirm_path_leaves_the_pr_cap_count_untouched() {
        // The cap (open_pr_count) is the worker's launch-time gate on NEW
        // Approved work — the confirm path adds no cap interaction: the
        // count reads exactly the same before and after the confirm
        // append. A confirmed row landing back `Approved` stays subject
        // to the cap's deferral (honored, never bypassed); one landing
        // back `Implementing` was already counted as in-flight.
        let (store, db_path) = temp_store("confirm-cap");
        let id = store.create_task("cap probe", "r").expect("create");
        to_implementing(&store, id);
        let before = store.open_pr_count("r").expect("count");
        store
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: EscalationReason::ResultsGate,
                },
                &format!("results_gate:{id}:1"),
            )
            .expect("park");
        store
            .record(
                id,
                &TaskEvent::PrOpenConfirmed {
                    actor: "cli:tester".into(),
                },
                &format!("open_pr:{id}:r"),
            )
            .expect("confirm");
        let after = store.open_pr_count("r").expect("count");
        assert_eq!(before, after, "the confirm append changes no cap input");
        clean(&db_path);
    }

    #[test]
    fn confirm_tail_gate_still_labels_a_committed_secret() {
        // The confirm path runs the SAME pre-push secret gate (unchanged):
        // a committed credential in the branch labels the scan — the tail
        // then parks SecurityFinding and refuses the push exactly as
        // every drive's tail does. The confirm bypasses nothing.
        let (root, _co, wt) = confirm_fixture("secret");
        let secret = format!("github_pat_{}", "B".repeat(40));
        std::fs::write(wt.join("leak.txt"), format!("pat = {secret}\n")).unwrap();
        factory_git::commit_all(&wt, "leak").unwrap();
        let touched = vec!["leak.txt".to_string()];
        let labels = prepush_secret_findings(&wt, "master", &touched, &[]).expect("scan");
        assert!(
            labels.iter().any(|l| l.contains("secret_in_diff:leak.txt")),
            "the file pass labels the committed secret: {labels:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tool_disclosure_staging_pairs_overlay_and_block() {
        // Catalog present: the task scratch gains `disclosure.yml` with
        // the pinned stance AND the catalog text comes back as the
        // block. The pairing (overlay + `--config` + block, all-or-
        // nothing) is pinned on the adapter side in
        // `factory_agent::build_spec` / `build_spec_disclosure_overlay_
        // is_atomic_and_spec_clean`; this test pins the staging half.
        let dir =
            std::env::temp_dir().join(format!("factory-flow-{}-disclose", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prompts = dir.join("prompts");
        let traces = dir.join("traces");
        std::fs::create_dir_all(&prompts).expect("mkdir prompts");
        std::fs::write(
            prompts.join("tool-disclosure.md"),
            "# catalog\n- `mcp__trilium_x` — does x\n",
        )
        .expect("write catalog");
        let block = stage_tool_disclosure(&prompts, &traces, 42).expect("block returned");
        assert!(block.contains("mcp__trilium_x"), "{block}");
        // The overlay lands in the SAME per-task scratch the other
        // /agent files stage into (traces_dir/../omp-state/task-<id>).
        let scratch = traces.parent().unwrap().join("omp-state").join("task-42");
        let yml = std::fs::read_to_string(scratch.join("disclosure.yml")).expect("overlay staged");
        assert!(yml.contains("xdev: true"), "{yml}");
        assert!(yml.contains("xdevDocs: catalog"), "{yml}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_disclosure_staging_absent_or_blank_catalog_is_baseline() {
        // Degradation: a missing (or blank) catalog stages NOTHING and
        // returns None — the launch stays byte-identical to the pre-
        // disclosure baseline (the argv half is pinned in
        // `factory_agent::omp_argv_shape`). No scratch directory is
        // even created for the disclosure.
        let dir = std::env::temp_dir().join(format!(
            "factory-flow-{}-disclose-absent",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let prompts = dir.join("prompts");
        let traces = dir.join("traces");
        std::fs::create_dir_all(&prompts).expect("mkdir prompts");
        assert_eq!(stage_tool_disclosure(&prompts, &traces, 43), None);
        // A blank catalog degrades the same way.
        std::fs::write(prompts.join("tool-disclosure.md"), "   \n ").expect("write blank");
        assert_eq!(stage_tool_disclosure(&prompts, &traces, 43), None);
        // Nothing staged for the task: no scratch, no overlay file.
        let scratch = traces.parent().unwrap().join("omp-state").join("task-43");
        assert!(!scratch.join("disclosure.yml").exists(), "nothing staged");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_skills_parses_packages_and_degrades() {
        // Fixture catalog: two valid packages + one malformed SKILL.md.
        // Additive knowledge degrades silently (the user AGENTS.md /
        // mcp.json staging philosophy): malformed dirs are skipped, a
        // missing dir or a zero-parseable dir yields None (no mount —
        // docker would fabricate an empty host dir otherwise).
        let _guard = MOUNTS_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("factory-flow-{}-skills", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("alpha")).expect("mkdir alpha");
        std::fs::write(
            dir.join("alpha/SKILL.md"),
            "---\nname: alpha-skill\ndescription: Alpha domain knowledge.\n---\n\n# Alpha\n",
        )
        .expect("write alpha");
        std::fs::create_dir_all(dir.join("beta")).expect("mkdir beta");
        std::fs::write(
            dir.join("beta/SKILL.md"),
            "---\nname: beta-skill\ndescription: \"Beta domain knowledge.\"\n---\n\n# Beta\n",
        )
        .expect("write beta");
        std::fs::create_dir_all(dir.join("broken")).expect("mkdir broken");
        std::fs::write(dir.join("broken/SKILL.md"), "no frontmatter at all\n")
            .expect("write broken");
        std::env::set_var("FACTORY_SKILLS_DIR", &dir);
        let staged = staged_skills().expect("two valid packages stage");
        assert_eq!(staged.packages.len(), 2, "{:?}", staged.packages);
        // Sorted by name for determinism; the malformed package is gone.
        assert_eq!(staged.packages[0].name, "alpha-skill");
        assert_eq!(staged.packages[0].package, "alpha");
        assert_eq!(staged.packages[0].description, "Alpha domain knowledge.");
        assert_eq!(staged.packages[1].name, "beta-skill");
        assert_eq!(staged.packages[1].package, "beta");
        assert_eq!(staged.packages[1].description, "Beta domain knowledge.");
        // The mount is the pinned ro skills bind at the fixture host.
        assert!(staged.mount.skills && staged.mount.read_only && !staged.mount.repo_store);
        assert_eq!(staged.mount.container, Path::new("/skills"));
        assert_eq!(staged.mount.host, dir);
        // Missing dir: None.
        std::env::set_var("FACTORY_SKILLS_DIR", dir.join("missing"));
        assert!(staged_skills().is_none(), "missing dir stages nothing");
        // Dir with only malformed packages (name but no description): None.
        let only_bad = dir.join("only-bad");
        std::fs::create_dir_all(only_bad.join("x")).expect("mkdir x");
        std::fs::write(only_bad.join("x/SKILL.md"), "---\nname: x\n---\n").expect("write x");
        std::env::set_var("FACTORY_SKILLS_DIR", &only_bad);
        assert!(
            staged_skills().is_none(),
            "zero parseable packages stage nothing"
        );
        std::env::remove_var("FACTORY_SKILLS_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn planner_and_implementer_launches_opt_in_to_the_skills_mount() {
        // The per-role opt-in (P3.10): both launches carry the staged
        // skills mount when the catalog parses; a missing catalog
        // degrades to no mount, never a launch failure. The omp-config
        // staging knobs ride fixtures too — `agent_mounts` fails the
        // launch on a missing 600-mode source (issue #38).
        let _guard = MOUNTS_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let dir =
            std::env::temp_dir().join(format!("factory-flow-{}-skilllaunch", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("factory")).expect("mkdir");
        std::fs::write(
            dir.join("factory/SKILL.md"),
            "---\nname: factory\ndescription: Factory ops knowledge.\n---\n",
        )
        .expect("write");
        let cfg_src = dir.join("cfg-src.yml");
        let models_src = dir.join("models-src.yml");
        std::fs::write(&cfg_src, "providers: fixture\n").expect("cfg");
        std::fs::write(&models_src, "models: fixture\n").expect("models");
        std::env::set_var("FACTORY_OMP_CONFIG", &cfg_src);
        std::env::set_var("FACTORY_OMP_MODELS", &models_src);
        std::env::set_var("FACTORY_OMP_MEMORIES", dir.join("memories"));
        std::env::set_var("FACTORY_SKILLS_DIR", &dir);
        let cfg = drift_repo("drifty");
        let traces = dir.join("traces");
        let planner = planner_launch(&cfg, &traces, 5, 1, None).expect("planner launch");
        let implementer = implementer_launch(&cfg, None, &traces, 5, Path::new("/wt/task-5"), 1)
            .expect("implementer launch");
        for launch in [&planner, &implementer] {
            assert!(
                launch.mounts.iter().any(|m| m.skills
                    && m.read_only
                    && m.container == Path::new("/skills")
                    && m.host == dir),
                "the staged skills mount rides the launch: {:?}",
                launch.mounts
            );
        }
        // Missing catalog: neither launch carries the mount.
        std::env::set_var("FACTORY_SKILLS_DIR", dir.join("missing"));
        let planner = planner_launch(&cfg, &traces, 5, 1, None).expect("planner launch");
        let implementer = implementer_launch(&cfg, None, &traces, 5, Path::new("/wt/task-5"), 1)
            .expect("implementer launch");
        for launch in [&planner, &implementer] {
            assert!(
                !launch.mounts.iter().any(|m| m.skills),
                "a missing catalog stages no mount: {:?}",
                launch.mounts
            );
        }
        std::env::remove_var("FACTORY_SKILLS_DIR");
        std::env::remove_var("FACTORY_OMP_CONFIG");
        std::env::remove_var("FACTORY_OMP_MODELS");
        std::env::remove_var("FACTORY_OMP_MEMORIES");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skills_prompt_block_lists_packages_and_the_no_discovery_rule() {
        let packages = vec![
            SkillRef {
                name: "alpha".into(),
                description: "Alpha domain.".into(),
                package: "alpha".into(),
            },
            SkillRef {
                name: "factory".into(),
                description: "Factory ops.".into(),
                package: "factory".into(),
            },
        ];
        let block = skills_prompt_block(&packages).expect("non-empty catalog blocks");
        assert!(
            block.contains("## Staged skill packages (orchestrator-owned)"),
            "{block}"
        );
        // One line per package: name — in-container path — description.
        assert!(
            block.contains("- alpha — /skills/alpha/SKILL.md — Alpha domain."),
            "{block}"
        );
        assert!(
            block.contains("- factory — /skills/factory/SKILL.md — Factory ops."),
            "{block}"
        );
        // The bound sentence: the list is the complete set, and the
        // pinned --no-skills is what makes it closed.
        assert!(
            block.contains("complete set of skill packages in this container"),
            "{block}"
        );
        assert!(block.contains("--no-skills"), "{block}");
        assert!(
            block.contains("nothing outside this list can steer the run"),
            "{block}"
        );
        // Position in the implementer prompt: between role text and the
        // approved plan (the drift rule keeps its adjacency to the plan).
        let prompt = implementer_prompt("ROLE", "h", "BODY", "TASK", "", None, Some(&block));
        assert!(
            prompt.starts_with("ROLE\n\n## Staged skill packages"),
            "{prompt}"
        );
        assert!(
            prompt.find("Staged skill packages").expect("block present")
                < prompt.find("## Approved plan").expect("plan present"),
            "the catalog reads before the plan it supports: {prompt}"
        );
        // The empty catalog is the no-block shape (byte-identical prompt).
        assert!(skills_prompt_block(&[]).is_none());
        let plain = implementer_prompt("ROLE", "h", "BODY", "TASK", "", None, None);
        assert_eq!(
            plain,
            "ROLE\n\n## Approved plan (hash `h`)\n\nBODY\n\n## Task\n\nTASK\n"
        );
    }

    #[test]
    fn effective_spec_carries_skills_mount_for_planner_and_implementer_only() {
        // PURE preview (no fs scan): planner + implementer identities
        // carry the ro /skills bind; the reviewer identity does NOT
        // (this slice opts reviewers out — their channel stays
        // review-guide). Existence/catalog is a live fact the preview
        // never sees (the documented honest-preview caveat).
        let _guard = MOUNTS_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("FACTORY_SKILLS_DIR", "/fixture/skills");
        let cfg = drift_repo("drifty");
        let planner = effective_spec(&cfg, None, 3, TaskState::Planning).expect("planner");
        let implementer =
            effective_spec(&cfg, None, 3, TaskState::Implementing).expect("implementer");
        let reviewer = effective_spec(&cfg, None, 3, TaskState::ChecksAndReview).expect("reviewer");
        for spec in [&planner, &implementer] {
            assert!(
                spec.mounts
                    .iter()
                    .any(|m| m.skills && m.read_only && m.container == Path::new("/skills")),
                "the preview identity carries the staged bind: {:?}",
                spec.mounts
            );
        }
        assert!(
            !reviewer.mounts.iter().any(|m| m.skills),
            "reviewers stay out this slice: {:?}",
            reviewer.mounts
        );
        // The review-guide mount is untouched for reviewers.
        assert!(reviewer
            .mounts
            .iter()
            .any(|m| m.container == Path::new("/review-guide") && m.read_only));
        std::env::remove_var("FACTORY_SKILLS_DIR");
    }
}
