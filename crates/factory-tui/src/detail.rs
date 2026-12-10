//! The per-task detail bundle: one read-only snapshot of every store read
//! the five tabs render. `load` is the crate's second store touchpoint and
//! stays a pure read — every sub-read is best-effort (a failed read renders
//! as `-`), so a half-visible task never blanks the pane and a registry
//! that cannot be read never fails the load (CI renders `-`).

use factory_core::budget::Usage;
use factory_core::event::Recorded;
use factory_core::finding::Finding;
use factory_core::repo::parse_registry;
use factory_core::state::Task;
use factory_store::{CiRollup, PlanRow, RunRow, Store, StoreError};

/// Everything the detail tabs render for one task. All fields are public so
/// the render tests can build one synthetically (no store needed).
#[derive(Debug, Default)]
pub struct DetailData {
    pub task_id: u64,
    pub projection: Option<Task>,
    pub events: Vec<Recorded>,
    /// The latest stored escalation packet, verbatim (the `pr_closed_unmerged`
    /// text `factory status` prints).
    pub escalation: Option<String>,
    /// Every stored packet, oldest first: `(reason, summary)`.
    pub escalation_history: Vec<(String, String)>,
    pub findings: Vec<(i64, String, Finding)>,
    pub verdicts: Vec<(String, String, bool)>,
    pub runs: Vec<RunRow>,
    pub live_runs: Vec<RunRow>,
    pub usage: Option<Usage>,
    /// `(pr_number, head_sha)` once a PR head is recorded.
    pub head: Option<(u64, String)>,
    /// CI rollup at `head` — only when the repo is registered (its
    /// `required_checks` define the rollup); otherwise `None` renders `-`.
    pub ci: Option<CiRollup>,
    pub approved_plan: Option<PlanRow>,
    pub latest_plan: Option<PlanRow>,
}

/// Load every detail read for `task_id` (repo is the selected row's repo,
/// needed for the CI registry lookup). Read-only; best-effort per field:
/// only the registry ladder can degrade CI, and it never fails the load.
pub fn load(store: &Store, task_id: u64, repo: &str) -> Result<DetailData, StoreError> {
    let head = store.latest_head(task_id).ok().flatten();
    let ci = match &head {
        Some((_pr, sha)) => {
            required_checks(repo).and_then(|req| store.ci_rollup(task_id, sha, &req).ok())
        }
        None => None,
    };
    Ok(DetailData {
        task_id,
        projection: store.project(task_id).ok(),
        events: store.replay(task_id).unwrap_or_default(),
        escalation: store.latest_escalation(task_id).ok().flatten(),
        escalation_history: store.escalations_for(task_id).unwrap_or_default(),
        findings: store.findings_all(task_id).unwrap_or_default(),
        verdicts: store.verdicts_for(task_id).unwrap_or_default(),
        runs: store.runs_for(task_id).unwrap_or_default(),
        live_runs: store.unfinished_runs(task_id).unwrap_or_default(),
        usage: store.usage(task_id).ok(),
        head,
        ci,
        approved_plan: store.approved_plan_version(task_id).ok().flatten(),
        latest_plan: store.latest_unapproved_plan(task_id).ok().flatten(),
    })
}

/// The registry text, best-effort: `$FACTORY_CONFIG` when set, else the
/// first readable installed location. The candidate LIST mirrors
/// factory-cli's registry resolver, which is private to that binary
/// crate and applies a stricter named-wins policy, so it cannot be
/// reused here; this policy is deliberately simpler (first readable
/// wins). Any read failure degrades to the next candidate, then to
/// None — CI renders `-`, never an error.
fn registry_text() -> Option<String> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("FACTORY_CONFIG") {
        if !p.is_empty() {
            candidates.push(p.into());
        }
    }
    candidates.push("/opt/factory/config/repos.toml".into());
    candidates.push("config/repos.toml".into());
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(&path) {
            return Some(text);
        }
    }
    None
}

/// The repo's `required_checks`, or None when the registry cannot be read,
/// cannot be parsed, or does not name the repo — every failure renders CI
/// as `-` instead of failing the detail load.
fn required_checks(repo: &str) -> Option<Vec<String>> {
    let text = registry_text()?;
    let repos = parse_registry(&text).ok()?;
    repos
        .into_iter()
        .find(|r| r.name == repo)
        .map(|r| r.required_checks)
}
