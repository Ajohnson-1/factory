//! The PR-confirm packet stage (15A §5.2, unit J): the foreman-side half
//! of `open_pr`'s human-confirm loop. The act engine AUDITS the `open_pr`
//! deferral ("human-confirm: the PR packet is unit J's delivery"); this
//! stage DELIVERS the packet: a ResultsGate-parked task in a packeted
//! episode whose verdict recommends `open_pr` gets one
//! `foreman_pr_confirm` outbox row — the bridge (14A sibling) renders the
//! Open PR button for that kind, and the CLI `factory open-pr` records the
//! confirm event. The foreman NEVER pushes: it posts the packet.
//!
//! ## Detection (pinned)
//!
//! Per `packeted` episode: the verdict lookup runs through the act
//! engine's exact envelope discipline (clean `ok` envelope, NOT
//! `over_cap`, `verdict.cluster_key` matching the episode key —
//! [`crate::acts::clean_verdict_for`]); options with
//! `verb == open_pr && recommended` are the trigger. For each such
//! option, each task in the episode is a candidate when its projection
//! is `Escalated` AND its newest escalation reason is `results_gate`
//! (the ResultsGate park IS the "work is committed, a human confirms"
//! shape). One-shot per task: ANY `foreman_pr_confirm` notification row
//! (pending, sent, or resolved —
//! [`Store::foreman_notifications_for`]) is the marker; the stage never
//! re-packets a task.
//!
//! ## The branch-completeness pre-check (foreman-side, read-only)
//!
//! The packet never promises a failing confirm (§5.3: the foreman
//! requests, the code judges — the daemon re-checks completeness itself
//! on confirm; this is the PACKET pre-check, not the authority). The four
//! read-only invocations mirror the daemon's `confirm_recheck` recipe:
//! `rev-parse --verify HEAD` (worktree), `status --porcelain` (worktree),
//! `rev-list --count origin/<base>..factory/task-<id>` (checkout — the
//! task branch and `origin/<base>` both live in the shared common dir),
//! `ls-files pr-assets/*` (worktree — a committed `.png`/`.svg` is the
//! §9 visual). Every invocation carries the two pins:
//! `safe.directory=*` (M1 precedent — the foreman runs as its own uid
//! against checkouts owned by another) and `--no-optional-locks` (a
//! read-only check must never write an index lock; the mounts are
//! read-only). A failing `rev-parse` is an UNBORN branch (a deficiency,
//! the packet goes degraded); a failing `status`/`rev-list`/`ls-files` is
//! a FAULT — the task is skipped with a voice line, never packeted on a
//! number the check could not read.
//!
//! The worktree path resolves event-log-first: the daemon records
//! `WorktreeCreated { path }` (dedup `worktree:<task_id>`) with the real
//! path at creation and the newest such event wins; the fallback is the
//! registry convention `<worktrees_root>/<repo>/task-<id>` (factory-git's
//! shape). The registry (checkout / base_branch / worktrees_root per
//! repo) comes from the REAL loader
//! ([`factory_core::repo::parse_registry`]) over the bridge's exact path
//! ladder (env, image-baked, worktree-relative) — never hand-parsed.
//!
//! ## The two bodies (pinned shapes)
//!
//! Complete (head + clean + commits ahead + visual): the facts block,
//! the PR-body draft (verdict root cause + the open_pr option's detail,
//! bounded at [`PR_BODY_DRAFT_CHARS`]), and the action line — honest that
//! the daemon pushes through the full gate chain and the PR cap may
//! defer. Degraded (any fact missing): the facts block with the real
//! values, then the manual path — the deficiency stated explicitly, the
//! worktree path, and the honest note that the Open PR button REFUSES
//! until the branch is complete (the daemon adopts a manually opened PR
//! with no re-dispatch).
//!
//! ## Failure shapes
//!
//! Pause (§3.4) skips the whole stage with ONE voice line (the act
//! stage's pattern). Per-task isolation: a checker fault, a store
//! failure, or an unreadable task row voices a line and counts as
//! skipped — a bad task never kills the stage, and the next tick retries
//! (no marker was written). An episode without a clean verdict is
//! voice-lined and skipped (the act engine's data-gap discipline).

use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use factory_core::event::TaskEvent;
use factory_core::repo::{self, RepoConfig};
use factory_core::state::TaskState;
use factory_store::{ForemanEpisode, Store, NOTIFY_FOREMAN_PR_CONFIRM};

use crate::clustering::{repo_of_task, EPISODE_PACKETED};
use crate::verdict::{ForemanOption, ForemanVerb, ForemanVerdict};
use crate::watcher::{is_paused, trunc_chars, ForemanError};

/// The escalation-reason wire name the detection gates on
/// ([`factory_core::event::EscalationReason`]'s `ResultsGate` serde name,
/// 12A): the ResultsGate park is the "the committed work IS the result,
/// a human confirms the PR" shape — the only park this packet answers.
pub const RESULTS_REASON: &str = "results_gate";
/// PR-body-draft bound (pinned: 800 — the verdict root cause + the
/// open_pr option's detail, as one truncated block).
pub const PR_BODY_DRAFT_CHARS: usize = 800;
/// The registry path ladder (the bridge's exact ladder, 14A): the env
/// override, then the image-baked copy (the Dockerfile bakes `config/` to
/// `/opt/factory/config`), then the worktree-relative copy.
pub const REGISTRY_ENV: &str = "FACTORY_CONFIG";
pub const REGISTRY_BAKED: &str = "/opt/factory/config/repos.toml";
pub const REGISTRY_RELATIVE: &str = "config/repos.toml";

/// The read-only branch-completeness facts of one task's branch
/// (15A §5.2): the same four facts the daemon's confirm re-check judges
/// (§5.3 — the code judges, the foreman requests), plus the two paths
/// the packet body quotes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchFacts {
    /// `rev-parse --verify HEAD` — empty when the branch has no commit.
    pub head: String,
    /// `status --porcelain` empty: no uncommitted work.
    pub clean: bool,
    /// `rev-list --count origin/<base>..factory/task-<id>`: the commits
    /// the PR would carry.
    pub commits_ahead: u32,
    /// A committed `.png`/`.svg` under `pr-assets/` (the §9 visual).
    pub visual: bool,
    /// The worktree the facts were read from (event log, else convention).
    pub worktree_path: String,
    /// The registry's base branch the count was taken against.
    pub base: String,
}

impl BranchFacts {
    /// Whether the branch is complete for a PR-confirm packet: a head,
    /// a clean tree, commits ahead of the base, and the §9 visual. The
    /// packet promises a working confirm only when every fact holds —
    /// an incomplete branch gets the degraded body, never the button.
    pub fn complete(&self) -> bool {
        !self.head.trim().is_empty() && self.clean && self.commits_ahead >= 1 && self.visual
    }
}

/// The foreman-side branch-completeness seam (15A §5.2): production is
/// [`GitBranchChecker`] (read-only git over the registry paths); the
/// hermetic tests drive the stage through a fake (no git, no docker).
pub trait BranchChecker {
    /// The four read-only checks for one task's branch. `Err` is a
    /// FAULT (an unreadable repo, a git failure on a read) — the stage
    /// isolates the task (voice line, skipped, retry next tick); it is
    /// never a packet.
    fn check(&self, task_id: u64, repo: &str) -> Result<BranchFacts, String>;
}

/// The fixed git invocation pins (M1 precedent, factory-git's `run_git`):
/// `safe.directory=*` — the foreman container runs as its own uid against
/// host checkouts owned by another (git's ownership guard would reject
/// every call); `--no-optional-locks` — a read-only check must never
/// write an index lock (the compose mounts are read-only, and the shared
/// checkout must never see a lock contest from a watcher).
pub fn git_args(dir: &Path, args: &[&str]) -> Vec<String> {
    let mut argv = vec![
        "git".to_string(),
        "-c".to_string(),
        "safe.directory=*".to_string(),
        "--no-optional-locks".to_string(),
        "-C".to_string(),
        dir.display().to_string(),
    ];
    argv.extend(args.iter().map(|s| s.to_string()));
    argv
}

/// The four read-only invocations, in the pinned order (the daemon's
/// `confirm_recheck` recipe, 15A §5.2): head (worktree), clean
/// (worktree), commits-ahead (CHECKOUT — the task branch and
/// `origin/<base>` both live in the shared common dir), visual
/// (worktree). Pure: the unit test pins the exact argv of each;
/// [`run_git`] executes them.
pub fn check_argv(worktree: &Path, checkout: &Path, base: &str, task_id: u64) -> Vec<Vec<String>> {
    let branch = format!("factory/task-{task_id}");
    vec![
        git_args(worktree, &["rev-parse", "--verify", "HEAD"]),
        git_args(worktree, &["status", "--porcelain"]),
        git_args(
            checkout,
            &["rev-list", "--count", &format!("origin/{base}..{branch}")],
        ),
        git_args(worktree, &["ls-files", "pr-assets/*"]),
    ]
}

/// Run one pinned argv, returning stdout on success. Stdin is closed so
/// git can never block waiting for a credential prompt (the factory-git
/// discipline). The failure text carries the command + stderr — the
/// stage's voice line is the operator-facing surface.
fn run_git(argv: &[String]) -> Result<String, String> {
    let (prog, rest) = argv
        .split_first()
        .expect("git_args always carries the program");
    let out = std::process::Command::new(prog)
        .args(rest)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| format!("git spawn {}: {e}", argv.join(" ")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "git {} failed: {}",
            argv.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// The production checker: read-only git over the registry paths. The
/// registry is parsed ONCE at construction (the real loader, strict);
/// the store is carried for the event-log worktree resolution.
pub struct GitBranchChecker {
    store: Store,
    repos: Vec<RepoConfig>,
}

impl GitBranchChecker {
    pub fn new(store: Store, repos: Vec<RepoConfig>) -> Self {
        Self { store, repos }
    }

    /// The production construction: the registry ladder
    /// ([`registry_ladder`]), parsed with the real loader
    /// ([`load_registry_at`]). A missing/unreadable/unparseable registry
    /// is an `Err` — [`crate::watcher::run`] announces it once and
    /// degrades the stage to skipped (the NoRunner discipline).
    pub fn from_env(store: Store) -> Result<Self, String> {
        let path = registry_ladder();
        Ok(Self::new(store, load_registry_at(&path)?))
    }
}

/// The registry path ladder (the bridge's exact ladder, 14A): the env
/// override (unconditional — a configured path that is missing fails
/// loudly, never silently falls through), then the image-baked copy,
/// then the worktree-relative copy.
pub fn registry_ladder() -> PathBuf {
    if let Some(raw) = std::env::var_os(REGISTRY_ENV) {
        return PathBuf::from(raw);
    }
    let baked = PathBuf::from(REGISTRY_BAKED);
    if baked.exists() {
        return baked;
    }
    PathBuf::from(REGISTRY_RELATIVE)
}

/// Parse the registry at `path` with the real loader
/// ([`factory_core::repo::parse_registry`] — strict, one bad entry fails
/// the whole load; the foreman never hand-parses the registry). The
/// error text names the path (operator-facing).
pub fn load_registry_at(path: &Path) -> Result<Vec<RepoConfig>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    repo::parse_registry(&text).map_err(|e| format!("parse {}: {e}", path.display()))
}

/// The worktree path resolution (pinned order): the EVENT LOG first —
/// the daemon records `WorktreeCreated { path }` (dedup
/// `worktree:<task_id>`) with the real path at creation, and the newest
/// such event wins (a re-provision overwrites the older path) — then the
/// registry convention `<worktrees_root>/<repo>/task-<id>` (factory-git's
/// shape) for a task whose event is absent.
fn worktree_path_for(store: &Store, task_id: u64, cfg: &RepoConfig) -> Result<PathBuf, String> {
    let events = store
        .replay(task_id)
        .map_err(|e| format!("replay task {task_id}: {e}"))?;
    if let Some(path) = events.iter().rev().find_map(|rec| match &rec.event {
        TaskEvent::WorktreeCreated { path } => Some(path.clone()),
        _ => None,
    }) {
        return Ok(PathBuf::from(path));
    }
    Ok(cfg
        .worktrees_root
        .join(&cfg.name)
        .join(format!("task-{task_id}")))
}

impl BranchChecker for GitBranchChecker {
    fn check(&self, task_id: u64, repo: &str) -> Result<BranchFacts, String> {
        let cfg = repo::find(&self.repos, repo)
            .ok_or_else(|| format!("repo {repo:?} not in the registry"))?;
        let worktree = worktree_path_for(&self.store, task_id, cfg)?;
        let argv = check_argv(&worktree, &cfg.checkout, &cfg.base_branch, task_id);
        // 1. head — a failing verify is an UNBORN branch (a deficiency,
        //    not a fault): the head stays empty and the packet goes
        //    degraded. A real fault (the worktree is gone) fails step 2
        //    anyway.
        let head = run_git(&argv[0]).unwrap_or_default();
        // 2. clean tree: uncommitted work is infra healing, never
        //    PR-confirm.
        let status = run_git(&argv[1])?;
        let clean = status.trim().is_empty();
        // 3. commits ahead of the base, counted from the CHECKOUT (the
        //    branch and `origin/<base>` both live in the shared common
        //    dir). A failing rev-list is a FAULT — a missing
        //    `origin/<base>` is not "zero commits": the packet never
        //    claims a number it could not read.
        let ahead = run_git(&argv[2])?;
        let commits_ahead = ahead.trim().parse::<u32>().unwrap_or(0);
        // 4. the §9 visual: a committed .png/.svg under pr-assets/
        //    (the create_pr gate hard-fails the drive without one).
        let files = run_git(&argv[3])?;
        let visual = files.lines().any(|line| {
            Path::new(line.trim()).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("png") || ext.eq_ignore_ascii_case("svg")
            })
        });
        Ok(BranchFacts {
            head: head.trim().to_string(),
            clean,
            commits_ahead,
            visual,
            worktree_path: worktree.display().to_string(),
            base: cfg.base_branch.clone(),
        })
    }
}

/// The §5.2 PR-confirm stage's tally. `packets` counts COMPLETE packets
/// enqueued, `degraded` the packets whose branch is incomplete (the body
/// states the deficiency + the manual path), `skipped` the candidate
/// tasks that got no packet — already-packeted (the one-shot marker), a
/// checker fault, or a store failure. Episodes the verdict lookup
/// skipped are voice-lined, not counted (the pinned report shape is the
/// three fields).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrConfirmStageReport {
    pub packets: usize,
    pub degraded: usize,
    pub skipped: usize,
}

/// One task's packet outcome (internal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PacketOutcome {
    Complete,
    Degraded,
    Skipped,
}

/// The §5.2 PR-confirm stage: every `packeted` episode → verdict
/// lookup → recommended `open_pr` → ResultsGate-parked tasks → the
/// one-shot check → the branch pre-check → ONE `foreman_pr_confirm`
/// packet per task. Pause suspends the stage with one voice line (§3.4,
/// the act stage's pattern). Per-task isolation: a bad task is
/// voice-lined and never kills the stage. `now` is the stage's clock
/// seam — the store stamps rows itself, so nothing reads it today; it
/// keeps the stage's shape aligned with the diagnosis/Q&A/act stages.
pub fn run_pr_confirm_stage(
    store: &Store,
    checker: &dyn BranchChecker,
    _now: &DateTime<Utc>,
    out: &mut impl Write,
) -> Result<PrConfirmStageReport, ForemanError> {
    let mut report = PrConfirmStageReport::default();
    if is_paused(store)? {
        // §3.4: the kill-switch suspends the stage like the act stage —
        // ONE voice line, watching continues.
        writeln!(out, "foreman pr-confirm: paused — packets deferred")?;
        let _ = out.flush();
        return Ok(report);
    }
    for ep in store.foreman_episodes_by_status(EPISODE_PACKETED)? {
        // Verdict lookup: the act engine's exact envelope discipline
        // (clean ok, within-cap, cluster_key exact) — the module docs.
        let Some(verdict) = crate::acts::clean_verdict_for(store, &ep)? else {
            writeln!(
                out,
                "foreman pr-confirm: episode {} — no ok diagnosis for the cluster key; skipped",
                ep.cluster_key
            )?;
            continue;
        };
        if !verdict
            .options
            .iter()
            .any(|o| o.verb == ForemanVerb::OpenPr && o.recommended)
        {
            // No recommended open_pr: the episode's packet is for the
            // other verbs — not this stage's worklist. Silent.
            continue;
        }
        for task_id in ep.task_ids.iter().copied() {
            // Per-task isolation: a bad task never kills the stage.
            match packet_task(store, checker, &ep, &verdict, task_id, out) {
                Ok(Some(PacketOutcome::Complete)) => report.packets += 1,
                Ok(Some(PacketOutcome::Degraded)) => report.degraded += 1,
                Ok(Some(PacketOutcome::Skipped)) => report.skipped += 1,
                Ok(None) => {} // not a candidate (state/reason/option gate) — silent
                Err(e) => {
                    writeln!(out, "foreman pr-confirm: task {task_id} failed: {e}")?;
                    report.skipped += 1;
                }
            }
        }
    }
    let _ = out.flush();
    Ok(report)
}

/// One task's candidate pass (pinned detection, module docs):
/// `Escalated` + newest escalation reason `results_gate` + no existing
/// `foreman_pr_confirm` row (ANY status — the one-shot marker) → the
/// branch pre-check → the packet. `Ok(None)` = not a candidate (the
/// state/reason/option gates — silent); the one-shot marker and a
/// checker fault are `Skipped` (the report's skipped bucket); store
/// failures propagate (the caller isolates).
fn packet_task(
    store: &Store,
    checker: &dyn BranchChecker,
    ep: &ForemanEpisode,
    verdict: &ForemanVerdict,
    task_id: u64,
    out: &mut impl Write,
) -> Result<Option<PacketOutcome>, ForemanError> {
    let task = store.project(task_id)?;
    if task.state != TaskState::Escalated {
        return Ok(None);
    }
    // The newest escalation's reason wire name (escalations_for is
    // id-ordered; pop = newest — the act engine's security-gate read).
    let reason = store
        .escalations_for(task_id)?
        .pop()
        .map(|(reason, _summary)| reason);
    if reason.as_deref() != Some(RESULTS_REASON) {
        return Ok(None);
    }
    // One-shot per task: any pr_confirm row (pending, sent, resolved)
    // is the marker — the stage never re-packets. The task IS a
    // candidate, so the skip counts in the report's skipped bucket
    // (silent Ok(None) would undercount — the pinned test).
    if !store
        .foreman_notifications_for(NOTIFY_FOREMAN_PR_CONFIRM, task_id)?
        .is_empty()
    {
        return Ok(Some(PacketOutcome::Skipped));
    }
    let repo = repo_of_task(store, Some(task_id))?;
    let facts = match checker.check(task_id, &repo) {
        Ok(facts) => facts,
        Err(e) => {
            // A fault is never a packet: voice-lined, skipped, retried
            // next tick (no marker was written).
            writeln!(
                out,
                "foreman pr-confirm: task {task_id} branch check failed: {e}"
            )?;
            return Ok(Some(PacketOutcome::Skipped));
        }
    };
    let complete = facts.complete();
    let option = verdict
        .options
        .iter()
        .find(|o| o.verb == ForemanVerb::OpenPr && o.recommended)
        .expect("the stage checked the recommendation before iterating");
    let body = if complete {
        render_complete_body(task_id, &repo, &facts, &pr_body_draft(verdict, option))
    } else {
        render_degraded_body(task_id, &repo, &facts)
    };
    // task_id set → the bridge resolves the channel repo from the task
    // row; `repo` is the routing fallback (the close-out act's shape).
    store.foreman_enqueue_notification(NOTIFY_FOREMAN_PR_CONFIRM, Some(task_id), &body, &repo)?;
    writeln!(
        out,
        "foreman pr-confirm: task {task_id} @ {repo} — {} packet enqueued (episode {})",
        if complete { "complete" } else { "degraded" },
        ep.cluster_key
    )?;
    Ok(Some(if complete {
        PacketOutcome::Complete
    } else {
        PacketOutcome::Degraded
    }))
}

/// The PR-body draft (pinned: the verdict's root cause + the open_pr
/// option's detail, as one block bounded at [`PR_BODY_DRAFT_CHARS`]).
fn pr_body_draft(verdict: &ForemanVerdict, option: &ForemanOption) -> String {
    trunc_chars(
        &format!("{}\n{}", verdict.root_cause.trim(), option.detail.trim()),
        PR_BODY_DRAFT_CHARS,
    )
}

/// The shared facts block (both bodies): the four facts + the branch +
/// base, in the pinned line order. An empty head renders `(none)` — the
/// degraded body states it as the deficiency, never as a blank line.
fn facts_block(task_id: u64, facts: &BranchFacts) -> String {
    let base = &facts.base;
    let head = if facts.head.trim().is_empty() {
        "(none)"
    } else {
        &facts.head
    };
    let clean = if facts.clean { "yes" } else { "no" };
    let visual = if facts.visual { "present" } else { "missing" };
    format!(
        "head: {head}\nbranch: factory/task-{task_id}\nbase: {base}\ncommits ahead of origin/{base}: {}\nworktree clean: {clean}\npr-assets visual: {visual}",
        facts.commits_ahead
    )
}

/// The COMPLETE packet body (pinned shape): header, facts block, the
/// PR-body draft (omitted when empty), and the action line. The action
/// line is honest about the gate chain + the PR cap (§5.2: the foreman
/// requests, the code judges — the daemon re-checks on confirm and the
/// confirm fire runs the full gate chain unchanged).
pub fn render_complete_body(task_id: u64, repo: &str, facts: &BranchFacts, draft: &str) -> String {
    let mut body = format!("PR confirm — task {task_id} @ {repo}\n\n");
    body.push_str(&facts_block(task_id, facts));
    body.push_str("\n\n");
    if !draft.trim().is_empty() {
        body.push_str("PR body draft:\n");
        body.push_str(draft);
        body.push_str("\n\n");
    }
    body.push_str(&format!(
        "Click **Open PR** (or run `factory open-pr {task_id}`) — the daemon pushes the branch and opens the PR through the full gate chain (scope/protected-path/secret gates apply; the PR cap may defer the launch)."
    ));
    body
}

/// The DEFICIENCY list (the daemon's `ConfirmRefusal` reasons, mirrored
/// verbatim — the packet and the daemon's re-check speak one language):
/// no head, dirty tree, no commits ahead, no §9 visual. An incomplete
/// fact set always carries at least one.
pub fn deficiencies(facts: &BranchFacts) -> Vec<String> {
    let mut out = Vec::new();
    if facts.head.trim().is_empty() {
        out.push("the branch has no commit head".to_string());
    }
    if !facts.clean {
        out.push(
            "the worktree is dirty (uncommitted work is infra healing, not PR-confirm)".to_string(),
        );
    }
    if facts.commits_ahead == 0 {
        out.push("the branch has no commits ahead of the base branch".to_string());
    }
    if !facts.visual {
        out.push("no .png/.svg asset is committed under pr-assets/ (§9)".to_string());
    }
    out
}

/// The DEGRADED packet body (pinned shape): header, facts block with
/// the REAL values, then the manual path — the deficiency stated
/// explicitly, the worktree path, and the honest note that the Open PR
/// button REFUSES until the branch is complete (§5.3: never promise a
/// failing confirm). The daemon adopts a manually opened PR with no
/// re-dispatch.
pub fn render_degraded_body(task_id: u64, repo: &str, facts: &BranchFacts) -> String {
    let defs = deficiencies(facts);
    let defs = if defs.is_empty() {
        // Unreachable: incomplete facts always carry ≥1 deficiency —
        // the backstop keeps the sentence grammatical if that ever
        // changes.
        "the branch is incomplete".to_string()
    } else {
        defs.join("; ")
    };
    format!(
        "PR confirm — task {task_id} @ {repo}\n\n{facts}\n\nManual push required: {defs}. From the worktree {wt}: commit/push the branch, open the PR on GitHub, then resume the task (Resume button or `factory escalate {task_id}`) — the daemon adopts the PR (no re-dispatch). The Open PR button refuses until the branch is complete.",
        facts = facts_block(task_id, facts),
        wt = facts.worktree_path,
    )
}

/// Test kit: the hermetic branch checker (the FakeHealer discipline —
/// canned facts behind the same trait, no git, no docker) shared by the
/// pr_confirm and watcher test modules.
#[cfg(test)]
pub mod testkit {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::BranchChecker;
    use super::BranchFacts;

    /// A canned branch checker: per-task facts (the default shape is
    /// COMPLETE), a per-task fault mode, a call counter. The git path is
    /// never touched.
    pub struct FakeBranchChecker {
        pub facts: HashMap<u64, BranchFacts>,
        pub fail_tasks: Vec<u64>,
        pub fail_msg: String,
        pub calls: AtomicU64,
    }

    impl FakeBranchChecker {
        /// Complete facts for every task.
        pub fn complete() -> Self {
            Self {
                facts: HashMap::new(),
                fail_tasks: Vec::new(),
                fail_msg: String::new(),
                calls: AtomicU64::new(0),
            }
        }
        /// Pin one task's facts (all others get [`default_facts`]).
        pub fn with_facts(task_id: u64, facts: BranchFacts) -> Self {
            let mut me = Self::complete();
            me.facts.insert(task_id, facts);
            me
        }
        /// Fail the check for the listed tasks with `msg`.
        pub fn failing_on(tasks: &[u64], msg: &str) -> Self {
            Self {
                fail_tasks: tasks.to_vec(),
                fail_msg: msg.to_string(),
                ..Self::complete()
            }
        }
    }

    impl BranchChecker for FakeBranchChecker {
        fn check(&self, task_id: u64, repo: &str) -> Result<BranchFacts, String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.fail_tasks.contains(&task_id) {
                return Err(self.fail_msg.clone());
            }
            Ok(self
                .facts
                .get(&task_id)
                .cloned()
                .unwrap_or_else(|| default_facts(task_id, repo)))
        }
    }

    /// The complete default facts (the shape a real complete branch
    /// produces): a head, clean, three commits ahead, a visual.
    pub fn default_facts(task_id: u64, repo: &str) -> BranchFacts {
        BranchFacts {
            head: format!("deadbeef{task_id:04}"),
            clean: true,
            commits_ahead: 3,
            visual: true,
            worktree_path: format!("/home/factory/factory-worktrees/{repo}/task-{task_id}"),
            base: "master".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clustering::testkit::usage;
    use crate::pr_confirm::testkit::{default_facts, FakeBranchChecker};
    use crate::verdict::{DiagnosisRecord, ForemanConfidence, ForemanOption, ForemanVerb};
    use factory_core::event::EscalationReason;
    use factory_core::state::TaskState;
    use factory_core::tier::RiskTier;
    use std::path::PathBuf;

    /// Throwaway db with a unique name; no state shared between tests
    /// (the store/foreman test idiom).
    struct TempDb(PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "factory-foreman-prconfirm-test-{tag}-{}-{nanos}-{}.sqlite3",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_file(&path);
            TempDb(path)
        }
        fn open(&self) -> Store {
            Store::open(&self.0).expect("open store")
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    /// Seed a task driven to `Escalated` (the store-test plan path:
    /// plan → approval → park — the watcher test's shape).
    fn seed_escalated(store: &Store, prompt: &str) -> u64 {
        let id = store.create_task(prompt, "factory").expect("create task");
        let steps: Vec<TaskEvent> = vec![
            TaskEvent::PlanningStarted {
                run_id: "p1".into(),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: "h1".into(),
                tier: RiskTier::Tier2,
            },
            TaskEvent::PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            TaskEvent::Escalated {
                reason: EscalationReason::ResultsGate,
            },
        ];
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store
                    .record(id, ev, &format!("seed-{id}-{i}"))
                    .expect("record"),
                "step {i}"
            );
        }
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Escalated
        );
        id
    }

    /// Seed a task driven to `Approved` (WorktreeCreated is legal from
    /// Approved only — the state machine's arm).
    fn seed_approved(store: &Store, prompt: &str) -> u64 {
        let id = store.create_task(prompt, "factory").expect("create task");
        let steps: Vec<TaskEvent> = vec![
            TaskEvent::PlanningStarted {
                run_id: "p1".into(),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: "h1".into(),
                tier: RiskTier::Tier2,
            },
            TaskEvent::PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
        ];
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store
                    .record(id, ev, &format!("seed-{id}-{i}"))
                    .expect("record"),
                "step {i}"
            );
        }
        id
    }

    /// The results_gate escalation row (the wire name).
    fn seed_results_gate(store: &Store, task_id: u64) {
        store
            .write_escalation(task_id, RESULTS_REASON, "spend cap hit, no PR")
            .expect("escalation row");
    }

    /// A verdict whose only option is `open_pr`, recommended or not.
    fn open_pr_verdict(key: &str, recommended: bool) -> ForemanVerdict {
        ForemanVerdict {
            cluster_key: key.to_string(),
            root_cause: "The implementer committed the work but the results gate parked it before any PR (event #1234).".to_string(),
            confidence: ForemanConfidence::High,
            evidence: vec!["event #1234: ResultsGate park".to_string()],
            options: vec![ForemanOption {
                verb: ForemanVerb::OpenPr,
                label: "open the PR from the committed branch".to_string(),
                detail: "the branch carries the committed work; a human confirms the push".to_string(),
                cost: "one human confirm".to_string(),
                risk: "the daemon re-checks completeness on confirm".to_string(),
                recommended,
            }],
            // The packet is human-confirm: the verdict never claims
            // autonomy for it (the act engine defers open_pr regardless).
            autonomous_ok: false,
        }
    }

    /// Record the verdict as a clean diagnosis row (the envelope the
    /// lookup parses — the act engine's shape).
    fn seed_diagnosis(store: &Store, verdict: &ForemanVerdict) {
        let record = DiagnosisRecord::ok(verdict.clone());
        let usage_json = serde_json::to_string(&usage(1_000)).expect("usage json");
        store
            .foreman_record_diagnosis(
                None,
                None,
                "cluster",
                &record.to_row_json(),
                &usage_json,
                None,
            )
            .expect("diagnosis");
    }

    /// Seed a packeted episode for the verdict's key.
    fn seed_packeted_episode(store: &Store, key: &str, task_ids: &[u64]) -> u64 {
        let ep = store
            .foreman_open_episode(key, &format!("cluster {key}"), task_ids)
            .expect("episode");
        store
            .foreman_update_episode_status(ep, EPISODE_PACKETED)
            .expect("packet");
        ep
    }

    /// The full hermetic seed: task + results_gate escalation + clean
    /// diagnosis + packeted episode. Returns the task id.
    fn seed_candidate(store: &Store, prompt: &str, key: &str) -> u64 {
        let task = seed_escalated(store, prompt);
        seed_results_gate(store, task);
        seed_diagnosis(store, &open_pr_verdict(key, true));
        seed_packeted_episode(store, key, &[task]);
        task
    }

    fn run_stage(store: &Store, checker: &dyn BranchChecker) -> (PrConfirmStageReport, String) {
        let mut buf: Vec<u8> = Vec::new();
        let report = run_pr_confirm_stage(store, checker, &Utc::now(), &mut buf).expect("stage");
        (report, String::from_utf8(buf).expect("utf8"))
    }

    fn pr_confirm_notes(store: &Store) -> Vec<factory_store::NotificationRow> {
        store
            .pending_notifications(100)
            .expect("notes")
            .into_iter()
            .filter(|n| n.kind == NOTIFY_FOREMAN_PR_CONFIRM)
            .collect()
    }

    /// The fixture registry (the real loader over it): paths that DO NOT
    /// EXIST on any test host, so a real git check faults deterministically.
    const FIXTURE_REGISTRY: &str = r#"
[[repos]]
name = "factory"
github = { owner = "test", repo = "factory" }
checkout = "/nonexistent/factory-checkout"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = []
protected_paths = []
env_allowlist = []
worktrees_root = "/nonexistent/worktrees"
required_checks = []
reviewers = ["correctness"]
registries = ["crates.io"]
egress_allow = []
secrets = []

[[repos]]
name = "other"
github = { owner = "test", repo = "other" }
checkout = "/nonexistent/other-checkout"
base_branch = "main"
runner_image = "factory-runner-rust:local"
checks = []
protected_paths = []
env_allowlist = []
worktrees_root = "/nonexistent/worktrees"
required_checks = []
reviewers = ["correctness"]
registries = ["crates.io"]
egress_allow = []
secrets = []
"#;

    fn fixture_registry() -> Vec<RepoConfig> {
        let dir = std::env::temp_dir().join(format!(
            "factory-prconfirm-registry-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("registry dir");
        let path = dir.join("repos.toml");
        std::fs::write(&path, FIXTURE_REGISTRY).expect("write fixture");
        let repos = load_registry_at(&path).expect("parse fixture");
        // The fixture is parsed once; the temp file goes with the dir.
        let _ = std::fs::remove_dir_all(&dir);
        repos
    }

    #[test]
    fn recommended_open_pr_with_complete_branch_enqueues_one_packet() {
        let db = TempDb::new("complete");
        let store = db.open();
        let task = seed_candidate(&store, "ship the fix", "pr-pending");
        let checker = FakeBranchChecker::complete();
        let (report, voice) = run_stage(&store, &checker);
        assert_eq!(report.packets, 1);
        assert_eq!(report.degraded, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(checker.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        let notes = pr_confirm_notes(&store);
        assert_eq!(notes.len(), 1);
        let note = &notes[0];
        assert_eq!(note.task_id, task);
        assert_eq!(note.repo, "factory");
        let facts = default_facts(task, "factory");
        let needles = [
            "PR confirm — task".to_string(),
            facts.head.clone(),
            format!("branch: factory/task-{task}"),
            "base: master".to_string(),
            "commits ahead of origin/master: 3".to_string(),
            "worktree clean: yes".to_string(),
            "pr-assets visual: present".to_string(),
            "PR body draft:".to_string(),
            "results gate parked".to_string(),
            "Click **Open PR**".to_string(),
            format!("factory open-pr {task}"),
            "the PR cap may defer the launch".to_string(),
        ];
        for needle in &needles {
            assert!(
                note.body.contains(needle.as_str()),
                "body lacks {needle:?}: {}",
                note.body
            );
        }
        assert!(voice.contains("complete packet enqueued"), "{voice}");
    }

    #[test]
    fn non_recommended_open_pr_packets_nothing() {
        let db = TempDb::new("not-recommended");
        let store = db.open();
        let task = seed_escalated(&store, "ship the fix");
        seed_results_gate(&store, task);
        seed_diagnosis(&store, &open_pr_verdict("pr-pending", false));
        seed_packeted_episode(&store, "pr-pending", &[task]);
        let (report, _) = run_stage(&store, &FakeBranchChecker::complete());
        assert_eq!(report, PrConfirmStageReport::default());
        assert!(pr_confirm_notes(&store).is_empty());
    }

    #[test]
    fn non_results_gate_escalation_packets_nothing() {
        let db = TempDb::new("other-reason");
        let store = db.open();
        let task = seed_escalated(&store, "ship the fix");
        // A different park reason (the newest row wins over any earlier
        // results_gate row).
        store
            .write_escalation(task, RESULTS_REASON, "earlier results gate")
            .expect("first escalation");
        store
            .write_escalation(task, "loop_cap", "looped")
            .expect("newest escalation");
        seed_diagnosis(&store, &open_pr_verdict("pr-pending", true));
        seed_packeted_episode(&store, "pr-pending", &[task]);
        let (report, _) = run_stage(&store, &FakeBranchChecker::complete());
        assert_eq!(report, PrConfirmStageReport::default());
        assert!(pr_confirm_notes(&store).is_empty());
    }

    #[test]
    fn non_escalated_task_packets_nothing() {
        let db = TempDb::new("not-escalated");
        let store = db.open();
        let task = store.create_task("moving work", "factory").expect("create");
        assert!(store
            .record(
                task,
                &TaskEvent::PlanningStarted {
                    run_id: "p1".into()
                },
                "seed-0"
            )
            .expect("record"));
        seed_results_gate(&store, task);
        seed_diagnosis(&store, &open_pr_verdict("pr-pending", true));
        seed_packeted_episode(&store, "pr-pending", &[task]);
        let (report, _) = run_stage(&store, &FakeBranchChecker::complete());
        assert_eq!(report, PrConfirmStageReport::default());
        assert!(pr_confirm_notes(&store).is_empty());
    }

    #[test]
    fn already_packeted_task_is_skipped_at_any_status() {
        let db = TempDb::new("one-shot");
        let store = db.open();
        let task = seed_candidate(&store, "ship the fix", "pr-pending");
        // The pending marker: the stage skips (counts as skipped).
        store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_PR_CONFIRM,
                Some(task),
                "PR confirm — task earlier",
                "factory",
            )
            .expect("marker");
        let (report, _) = run_stage(&store, &FakeBranchChecker::complete());
        assert_eq!(report.packets, 0);
        assert_eq!(report.skipped, 1, "the one-shot skip counts as skipped");
        // Sent: still skipped.
        let note = store
            .foreman_notifications_for(NOTIFY_FOREMAN_PR_CONFIRM, task)
            .expect("rows")
            .remove(0);
        store
            .mark_notification_sent(note.id, "msg-1", "thread-1")
            .expect("sent");
        let (report2, _) = run_stage(&store, &FakeBranchChecker::complete());
        assert_eq!(report2.packets, 0);
        // Resolved: STILL skipped — a resolved packet is the marker too.
        store.mark_notification_resolved(note.id).expect("resolved");
        let (report3, _) = run_stage(&store, &FakeBranchChecker::complete());
        assert_eq!(report3.packets, 0);
        assert_eq!(
            store
                .foreman_notifications_for(NOTIFY_FOREMAN_PR_CONFIRM, task)
                .expect("rows")
                .len(),
            1,
            "no re-packeting at any status"
        );
    }

    #[test]
    fn episode_without_ok_verdict_is_skipped_with_a_voice_line() {
        let db = TempDb::new("no-verdict");
        let store = db.open();
        let task = seed_escalated(&store, "ship the fix");
        seed_results_gate(&store, task);
        // A failed envelope + an over-cap envelope: neither is a source.
        let failed = DiagnosisRecord::failed("run crashed");
        let failed_usage = serde_json::to_string(&usage(0)).expect("usage");
        store
            .foreman_record_diagnosis(
                None,
                None,
                "cluster",
                &failed.to_row_json(),
                &failed_usage,
                None,
            )
            .expect("failed diagnosis");
        let over = DiagnosisRecord::over_cap(open_pr_verdict("pr-pending", true));
        let over_usage = serde_json::to_string(&usage(9_000_000)).expect("usage");
        store
            .foreman_record_diagnosis(
                None,
                None,
                "cluster",
                &over.to_row_json(),
                &over_usage,
                None,
            )
            .expect("over-cap diagnosis");
        seed_packeted_episode(&store, "pr-pending", &[task]);
        let (report, voice) = run_stage(&store, &FakeBranchChecker::complete());
        assert_eq!(report, PrConfirmStageReport::default());
        assert!(
            voice.contains("no ok diagnosis for the cluster key"),
            "{voice}"
        );
        assert!(pr_confirm_notes(&store).is_empty());
    }

    #[test]
    fn multiple_tasks_in_episode_packet_per_task() {
        let db = TempDb::new("multi-task");
        let store = db.open();
        let a = seed_escalated(&store, "work a");
        seed_results_gate(&store, a);
        let b = seed_escalated(&store, "work b");
        seed_results_gate(&store, b);
        seed_diagnosis(&store, &open_pr_verdict("multi", true));
        seed_packeted_episode(&store, "multi", &[a, b]);
        let (report, _) = run_stage(&store, &FakeBranchChecker::complete());
        assert_eq!(report.packets, 2);
        let notes = pr_confirm_notes(&store);
        assert_eq!(notes.len(), 2);
        let mut ids: Vec<u64> = notes.iter().map(|n| n.task_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![a.min(b), a.max(b)]);
    }

    #[test]
    fn degraded_dirty_branch_states_the_deficiency_and_manual_path() {
        let db = TempDb::new("degraded-dirty");
        let store = db.open();
        let task = seed_candidate(&store, "ship the fix", "pr-pending");
        let mut facts = default_facts(task, "factory");
        facts.clean = false;
        let (report, _) = run_stage(&store, &FakeBranchChecker::with_facts(task, facts.clone()));
        assert_eq!(report.degraded, 1);
        assert_eq!(report.packets, 0);
        let note = &pr_confirm_notes(&store)[0];
        assert!(note.body.contains("worktree clean: no"), "{}", note.body);
        assert!(
            note.body.contains(
                "the worktree is dirty (uncommitted work is infra healing, not PR-confirm)"
            ),
            "{}",
            note.body
        );
        assert!(
            note.body
                .contains(&format!("From the worktree {}:", facts.worktree_path)),
            "{}",
            note.body
        );
        assert!(
            note.body
                .contains("The Open PR button refuses until the branch is complete."),
            "{}",
            note.body
        );
        assert!(
            note.body
                .contains("the daemon adopts the PR (no re-dispatch)"),
            "{}",
            note.body
        );
        // Degraded never promises the button, never carries the draft.
        assert!(!note.body.contains("Click **Open PR**"), "{}", note.body);
        assert!(!note.body.contains("PR body draft:"), "{}", note.body);
    }

    #[test]
    fn degraded_zero_commits_and_no_visual_state_their_deficiencies() {
        let db = TempDb::new("degraded-commits");
        let store = db.open();
        let task = seed_candidate(&store, "ship the fix", "pr-pending");
        let mut facts = default_facts(task, "factory");
        facts.commits_ahead = 0;
        let (report, _) = run_stage(&store, &FakeBranchChecker::with_facts(task, facts.clone()));
        assert_eq!(report.degraded, 1);
        let note = &pr_confirm_notes(&store)[0];
        assert!(
            note.body.contains("commits ahead of origin/master: 0"),
            "{}",
            note.body
        );
        assert!(
            note.body
                .contains("the branch has no commits ahead of the base branch"),
            "{}",
            note.body
        );

        // A second task, no visual: the same honest shape.
        let db2 = TempDb::new("degraded-visual");
        let store2 = db2.open();
        let task2 = seed_candidate(&store2, "ship the fix", "pr-pending");
        let mut facts2 = default_facts(task2, "factory");
        facts2.visual = false;
        let (report2, _) = run_stage(
            &store2,
            &FakeBranchChecker::with_facts(task2, facts2.clone()),
        );
        assert_eq!(report2.degraded, 1);
        let note2 = &pr_confirm_notes(&store2)[0];
        assert!(
            note2.body.contains("pr-assets visual: missing"),
            "{}",
            note2.body
        );
        assert!(
            note2
                .body
                .contains("no .png/.svg asset is committed under pr-assets/ (§9)"),
            "{}",
            note2.body
        );
    }

    #[test]
    fn degraded_no_head_renders_none_and_the_deficiency() {
        let db = TempDb::new("degraded-nohead");
        let store = db.open();
        let task = seed_candidate(&store, "ship the fix", "pr-pending");
        let mut facts = default_facts(task, "factory");
        facts.head = String::new();
        let (report, _) = run_stage(&store, &FakeBranchChecker::with_facts(task, facts));
        assert_eq!(report.degraded, 1);
        let note = &pr_confirm_notes(&store)[0];
        assert!(note.body.contains("head: (none)"), "{}", note.body);
        assert!(
            note.body.contains("the branch has no commit head"),
            "{}",
            note.body
        );
    }

    #[test]
    fn checker_fault_is_isolated_with_a_voice_line_and_the_episode_survives() {
        let db = TempDb::new("fault");
        let store = db.open();
        let a = seed_escalated(&store, "work a");
        seed_results_gate(&store, a);
        let b = seed_escalated(&store, "work b");
        seed_results_gate(&store, b);
        seed_diagnosis(&store, &open_pr_verdict("faulty", true));
        seed_packeted_episode(&store, "faulty", &[a, b]);
        // Task a's check faults; task b still gets its packet (the
        // per-task isolation the stage promises).
        let checker = FakeBranchChecker::failing_on(&[a], "git spawn: no such file");
        let (report, voice) = run_stage(&store, &checker);
        assert_eq!(report.packets, 1);
        assert_eq!(report.skipped, 1);
        assert!(
            voice.contains(&format!("task {a} branch check failed")),
            "{voice}"
        );
        let notes = pr_confirm_notes(&store);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].task_id, b);
    }

    #[test]
    fn pause_skips_the_stage_with_one_voice_line() {
        let db = TempDb::new("pause");
        let store = db.open();
        seed_candidate(&store, "ship the fix", "pr-pending");
        crate::watcher::set_pause(&store, true).expect("pause");
        let (report, voice) = run_stage(&store, &FakeBranchChecker::complete());
        assert_eq!(report, PrConfirmStageReport::default());
        assert!(voice.contains("paused — packets deferred"), "{voice}");
        assert!(pr_confirm_notes(&store).is_empty());
        // Resume: the packet flows.
        crate::watcher::set_pause(&store, false).expect("resume");
        let (report2, _) = run_stage(&store, &FakeBranchChecker::complete());
        assert_eq!(report2.packets, 1);
    }

    #[test]
    fn report_counts_packets_degraded_and_skipped_together() {
        let db = TempDb::new("counting");
        let store = db.open();
        let a = seed_escalated(&store, "work a"); // complete → packet
        seed_results_gate(&store, a);
        let b = seed_escalated(&store, "work b"); // dirty → degraded
        seed_results_gate(&store, b);
        let c = seed_escalated(&store, "work c"); // already packeted → skipped
        seed_results_gate(&store, c);
        let d = seed_escalated(&store, "work d"); // checker fault → skipped
        seed_results_gate(&store, d);
        seed_diagnosis(&store, &open_pr_verdict("mixed", true));
        seed_packeted_episode(&store, "mixed", &[a, b, c, d]);
        let c_marker = store
            .foreman_enqueue_notification(
                NOTIFY_FOREMAN_PR_CONFIRM,
                Some(c),
                "PR confirm — earlier",
                "factory",
            )
            .expect("marker");
        // Sent — the realistic marker shape (the bridge posted it a tick
        // ago): the skip still counts, and the pending-notes assertion
        // below stays exactly the two packets this stage enqueued.
        store
            .mark_notification_sent(c_marker, "msg-c", "thread-c")
            .expect("sent");
        let mut checker = FakeBranchChecker::complete();
        let mut dirty = default_facts(b, "factory");
        dirty.clean = false;
        checker.facts.insert(b, dirty);
        checker.fail_tasks.push(d);
        let (report, _) = run_stage(&store, &checker);
        assert_eq!(report.packets, 1);
        assert_eq!(report.degraded, 1);
        assert_eq!(report.skipped, 2);
        assert_eq!(pr_confirm_notes(&store).len(), 2);
    }

    #[test]
    fn tick_integration_packets_within_a_full_tick() {
        let db = TempDb::new("tick");
        let store = db.open();
        let task = seed_candidate(&store, "ship the fix", "pr-pending");
        let checker = FakeBranchChecker::complete();
        let mut buf: Vec<u8> = Vec::new();
        let report = crate::watcher::tick_once(&store, None, None, None, Some(&checker), &mut buf)
            .expect("tick");
        assert_eq!(report.pr_confirm_packets, 1);
        assert_eq!(report.pr_confirm_degraded, 0);
        let notes = pr_confirm_notes(&store);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].task_id, task);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("pr-confirm"), "{text}");
    }

    #[test]
    fn git_argv_pins_the_read_only_invocations() {
        let wt = Path::new("/wt/factory/task-42");
        let co = Path::new("/co/factory");
        let argv = check_argv(wt, co, "master", 42);
        let pin: Vec<String> = ["git", "-c", "safe.directory=*", "--no-optional-locks"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let expected: Vec<Vec<String>> = vec![
            [
                pin.to_vec(),
                vec!["-C".to_string(), "/wt/factory/task-42".to_string()],
                vec![
                    "rev-parse".to_string(),
                    "--verify".to_string(),
                    "HEAD".to_string(),
                ],
            ]
            .concat(),
            [
                pin.to_vec(),
                vec!["-C".to_string(), "/wt/factory/task-42".to_string()],
                vec!["status".to_string(), "--porcelain".to_string()],
            ]
            .concat(),
            [
                pin.to_vec(),
                vec!["-C".to_string(), "/co/factory".to_string()],
                vec![
                    "rev-list".to_string(),
                    "--count".to_string(),
                    "origin/master..factory/task-42".to_string(),
                ],
            ]
            .concat(),
            [
                pin.to_vec(),
                vec!["-C".to_string(), "/wt/factory/task-42".to_string()],
                vec!["ls-files".to_string(), "pr-assets/*".to_string()],
            ]
            .concat(),
        ];
        assert_eq!(argv, expected);
    }

    #[test]
    fn registry_lookup_uses_the_real_loader_on_a_fixture() {
        let repos = fixture_registry();
        assert_eq!(repos.len(), 2);
        let cfg = repo::find(&repos, "factory").expect("factory entry");
        assert_eq!(cfg.checkout, PathBuf::from("/nonexistent/factory-checkout"));
        assert_eq!(cfg.base_branch, "master");
        assert_eq!(cfg.worktrees_root, PathBuf::from("/nonexistent/worktrees"));
        assert!(repo::find(&repos, "nope").is_none());
        // The real checker: an unknown repo fails loudly; a known repo
        // resolves the worktree by convention (no event) and faults on
        // the nonexistent fixture paths — never a silent packet.
        let db = TempDb::new("checker");
        let store = db.open();
        let task = store.create_task("x", "factory").expect("create");
        let checker = GitBranchChecker::new(store, repos);
        let err = checker.check(task, "nope").expect_err("unknown repo");
        assert!(err.contains("not in the registry"), "{err}");
        let err = checker
            .check(task, "factory")
            .expect_err("the fixture paths do not exist");
        assert!(!err.is_empty());
        // An unreadable registry file is a load error naming the path.
        let err =
            load_registry_at(Path::new("/nonexistent/repos.toml")).expect_err("missing registry");
        assert!(err.contains("read /nonexistent/repos.toml"), "{err}");
        // A malformed registry fails the strict parse.
        let dir = std::env::temp_dir().join(format!(
            "factory-prconfirm-bad-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("bad dir");
        let bad = dir.join("repos.toml");
        std::fs::write(&bad, "[[repos]]\nname = \"x\"\ninvented_key = 1\n").expect("write");
        let err = load_registry_at(&bad).expect_err("strict parse");
        assert!(err.contains("parse"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktree_path_reads_the_event_log_then_falls_back_to_convention() {
        let repos = fixture_registry();
        let cfg = repo::find(&repos, "factory").expect("factory entry");
        let db = TempDb::new("wt-path");
        let store = db.open();
        // No WorktreeCreated event: the registry convention.
        let plain = store.create_task("plain", "factory").expect("create");
        assert_eq!(
            worktree_path_for(&store, plain, cfg).expect("path"),
            PathBuf::from(format!("/nonexistent/worktrees/factory/task-{plain}"))
        );
        // The event log wins: the newest WorktreeCreated path.
        let tracked = seed_approved(&store, "tracked");
        store
            .record(
                tracked,
                &TaskEvent::WorktreeCreated {
                    path: "/old/wt".into(),
                },
                &format!("worktree:{tracked}"),
            )
            .expect("record worktree");
        assert_eq!(
            worktree_path_for(&store, tracked, cfg).expect("path"),
            PathBuf::from("/old/wt")
        );
        // A re-provision overwrites: the NEWEST event wins.
        store
            .record(
                tracked,
                &TaskEvent::WorktreeCreated {
                    path: "/new/wt".into(),
                },
                &format!("worktree:{tracked}:2"),
            )
            .expect("record re-provision");
        assert_eq!(
            worktree_path_for(&store, tracked, cfg).expect("path"),
            PathBuf::from("/new/wt")
        );
    }

    #[test]
    fn body_shapes_are_pinned() {
        let facts = BranchFacts {
            head: "abc123".to_string(),
            clean: true,
            commits_ahead: 2,
            visual: true,
            worktree_path: "/w".to_string(),
            base: "main".to_string(),
        };
        let complete = render_complete_body(7, "factory", &facts, "the draft");
        assert_eq!(
            complete,
            "PR confirm — task 7 @ factory\n\n\
             head: abc123\nbranch: factory/task-7\nbase: main\n\
             commits ahead of origin/main: 2\nworktree clean: yes\n\
             pr-assets visual: present\n\nPR body draft:\nthe draft\n\n\
             Click **Open PR** (or run `factory open-pr 7`) — the daemon \
             pushes the branch and opens the PR through the full gate \
             chain (scope/protected-path/secret gates apply; the PR cap \
             may defer the launch)."
        );
        // An empty draft omits the draft section (the header + facts +
        // action line stay).
        let no_draft = render_complete_body(7, "factory", &facts, "");
        assert!(!no_draft.contains("PR body draft"));
        assert!(no_draft.contains("Click **Open PR**"));
        // Degraded: the real values + the manual path, deficiencies in
        // the pinned order (head, clean, commits, visual).
        let mut incomplete = facts.clone();
        incomplete.clean = false;
        incomplete.commits_ahead = 0;
        incomplete.visual = false;
        let degraded = render_degraded_body(7, "factory", &incomplete);
        assert!(
            degraded.starts_with(
                "PR confirm — task 7 @ factory\n\n\
                 head: abc123\nbranch: factory/task-7\nbase: main\n\
                 commits ahead of origin/main: 0\nworktree clean: no\n\
                 pr-assets visual: missing\n\n"
            ),
            "{degraded}"
        );
        assert!(
            degraded.contains(
                "Manual push required: the worktree is dirty (uncommitted work is \
                 infra healing, not PR-confirm); the branch has no commits ahead \
                 of the base branch; no .png/.svg asset is committed under \
                 pr-assets/ (§9). From the worktree /w: commit/push the branch, \
                 open the PR on GitHub, then resume the task (Resume button or \
                 `factory escalate 7`) — the daemon adopts the PR (no \
                 re-dispatch). The Open PR button refuses until the branch is \
                 complete."
            ),
            "{degraded}"
        );
    }

    #[test]
    fn draft_is_bounded_at_800_chars() {
        let mut verdict = open_pr_verdict("k", true);
        verdict.root_cause = "x".repeat(2_000);
        let option = verdict.options[0].clone();
        let draft = pr_body_draft(&verdict, &option);
        assert!(
            draft.chars().count() <= PR_BODY_DRAFT_CHARS,
            "draft {} chars",
            draft.chars().count()
        );
        assert!(draft.ends_with('…'), "the truncation marker survives");
    }
}
