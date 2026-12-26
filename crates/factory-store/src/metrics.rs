//! The shared status aggregate (AC: "same numbers as `factory status`") +
//! the additive reads the web dashboard needs.
//!
//! [`StatusAggregate::compute`] extracts the four aggregate blocks of
//! `cmd_status_at` VERBATIM — outcome (regressed/merged + the watched-days
//! consensus rule), merged week (7d window, per repo, total, `3*7/7`
//! target), drift per repo, overhead per tier with the knob-consensus
//! threshold + the OVERHEAD-ALERT flag. `cmd_status_at` formats from it, and
//! the web serves the same aggregate: structural equality, not duplicated
//! logic.
//!
//! The additive reads (`open_escalations`, `stop_request_peek`,
//! `role_usage_totals`, `tier_usage_totals`, `task_created_ats`,
//! `outcome_regressed_tasks`) are dashboard-only: they never feed a gate,
//! and every one is a read the task tables already answer.

use chrono::{DateTime, Utc};
use factory_core::repo::{
    find, RepoConfig, DEFAULT_OUTCOME_WATCH_DAYS, DEFAULT_VERIFICATION_OVERHEAD_RATIO_MAX,
};
use serde::Serialize;

use crate::{Store, StoreError, TaskRow};

/// The weekly-merge window the M6 throughput target is read against (the
/// one line whose reading depends on "now"; `cmd_status_at` pins the clock).
pub const MERGED_WINDOW_DAYS: i64 = 7;

/// The M6 throughput target per window: ≥3 merges per 7 days, scaled
/// exactly (round-2 nit on #16: widening the window scales the target with
/// it, so no future window can lie).
pub fn target_in_window(window_days: i64) -> usize {
    (3 * window_days / 7).max(0) as usize
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutcomeBlock {
    pub merged: usize,
    pub regressed: usize,
    /// The registry's `outcome_watch_days` when every repo agrees (via the
    /// core getter, so absence reports the default); one global line cannot
    /// carry per-repo windows, so a disagreeing or absent registry shows the
    /// shipped default constant.
    pub watched_days: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergedWeekBlock {
    pub window_days: i64,
    pub per_repo: Vec<(String, usize)>,
    pub total: usize,
    pub target_in_window: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OverheadRow {
    pub tier: String,
    pub verification: i64,
    pub implementation: i64,
    /// The registry's `verification_overhead_ratio_max` knob resolved by the
    /// consensus rule: one distinct knob value among the repos hosting this
    /// tier's tasks is that tier's threshold; absent or disagreeing knobs,
    /// the shipped default constant.
    pub threshold: f64,
    /// `verification / implementation` — `0.0` when the implementation side
    /// is zero (the ratio is undefined there; the renderer skips the row).
    pub ratio: f64,
    pub alert: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatusAggregate {
    pub outcome: OutcomeBlock,
    pub merged: MergedWeekBlock,
    /// Per `(repo, drifted, total)`; rows with `total == 0` render nothing
    /// (a repo with no tasks has no denominator).
    pub drift: Vec<(String, usize, usize)>,
    pub overhead: Vec<OverheadRow>,
}

impl StatusAggregate {
    /// The four aggregate blocks, computed exactly where `cmd_status_at`
    /// used to compute them inline.
    pub fn compute(
        store: &Store,
        rows: &[TaskRow],
        repos: &[RepoConfig],
        now: DateTime<Utc>,
    ) -> Result<StatusAggregate, StoreError> {
        // M5 P2 outcome aggregate.
        let (merged, regressed) = store.outcome_stats()?;
        let watched_days = {
            let windows: Vec<u32> = repos.iter().map(|c| c.outcome_watch_days()).collect();
            match windows.first().copied() {
                Some(d) if windows.iter().all(|w| *w == d) => d,
                _ => DEFAULT_OUTCOME_WATCH_DAYS,
            }
        };
        // M6 exit instrument: the weekly merge rate from `Merged` event
        // timestamps (`merged_counts_since`), the same timestamped fact the
        // outcome watcher already walks.
        let since =
            now - chrono::TimeDelta::try_days(MERGED_WINDOW_DAYS).expect("a whole-number window");
        let per_repo = store.merged_counts_since(since)?;
        let total: usize = per_repo.iter().map(|(_, n)| n).sum();
        // A2 scope-drift aggregate.
        let drift = store.drift_stats()?;
        // A8 verification-overhead aggregate + the knob-consensus threshold.
        let overhead = store
            .overhead_stats()?
            .into_iter()
            .map(|(tier, verification, implementation)| {
                let threshold = {
                    let knobs: Vec<f64> = rows
                        .iter()
                        .filter(|r| r.tier.as_deref() == Some(tier.as_str()))
                        .filter_map(|r| {
                            find(repos, &r.repo).and_then(|c| c.verification_overhead_ratio_max)
                        })
                        .collect();
                    match knobs.first().copied() {
                        Some(x) if knobs.iter().all(|k| *k == x) => x,
                        _ => DEFAULT_VERIFICATION_OVERHEAD_RATIO_MAX,
                    }
                };
                let ratio = if implementation == 0 {
                    0.0
                } else {
                    verification as f64 / implementation as f64
                };
                let alert = implementation != 0 && ratio > threshold;
                OverheadRow {
                    tier,
                    verification,
                    implementation,
                    threshold,
                    ratio,
                    alert,
                }
            })
            .collect();
        Ok(StatusAggregate {
            outcome: OutcomeBlock {
                merged,
                regressed,
                watched_days,
            },
            merged: MergedWeekBlock {
                window_days: MERGED_WINDOW_DAYS,
                per_repo,
                total,
                target_in_window: target_in_window(MERGED_WINDOW_DAYS),
            },
            drift,
            overhead,
        })
    }
}

/// One open escalation packet on a non-terminal task (the dashboard's
/// escalations/anomalies block): counts derived from events, never prose.
#[derive(Debug, Clone, Serialize)]
pub struct OpenEscalation {
    pub task_id: u64,
    pub state: String,
    pub reason: String,
    pub summary: String,
    pub at: String,
}

/// Per-role (or per-tier) usage totals: `(name, tokens, tool_calls, runs)`.
#[derive(Debug, Clone, Serialize)]
pub struct UsageTotal {
    pub name: String,
    pub tokens: i64,
    pub tool_calls: i64,
    pub runs: i64,
}

impl Store {
    /// Escalation packets on tasks that are NOT terminal: the open list the
    /// dashboard renders (task, reason, age — age is the packet's own `at`).
    /// The terminal-state names mirror `TERMINAL_NAMES` in `sqlite.rs`
    /// (`TaskState::is_terminal`); the stored form is the serde name.
    pub fn open_escalations(&self) -> Result<Vec<OpenEscalation>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT e.task_id, t.state, e.reason, e.summary, e.at \
             FROM escalations e JOIN tasks t ON t.id = e.task_id \
             WHERE t.state NOT IN ('Merged', 'Cancelled', 'Rejected') \
             ORDER BY e.id",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(OpenEscalation {
                    task_id: r.get::<_, i64>(0)?.max(0) as u64,
                    state: r.get(1)?,
                    reason: r.get(2)?,
                    summary: r.get(3)?,
                    at: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The stop-latch state WITHOUT consuming it: `take_stop` is the daemon's
    /// one-shot read+delete (12A §9); the dashboard must only PEEK (spec:
    /// "the regulator-latch state if exposed by the store"). `None` = no
    /// stop request pending.
    pub fn stop_request_peek(&self) -> Result<Option<bool>, StoreError> {
        let conn = self.conn()?;
        let value: Option<String> = conn
            .query_row(
                "SELECT value FROM daemon_control WHERE key = 'stop'",
                [],
                |r| r.get(0),
            )
            .ok();
        Ok(value.map(|v| v == "force"))
    }

    /// Tokens/tool-calls/runs by role string (the `agent_runs.role` names
    /// `start_run` writes in production).
    pub fn role_usage_totals(&self) -> Result<Vec<UsageTotal>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT role, COALESCE(SUM(tokens), 0), COALESCE(SUM(tool_calls), 0), COUNT(*) \
             FROM agent_runs GROUP BY role ORDER BY role",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(UsageTotal {
                    name: r.get(0)?,
                    tokens: r.get(1)?,
                    tool_calls: r.get(2)?,
                    runs: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The same totals by the task's projected tier (`tasks.tier`); rows
    /// whose task has no tier cannot attribute and form no row (same rule as
    /// [`Store::overhead_stats`]).
    pub fn tier_usage_totals(&self) -> Result<Vec<UsageTotal>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT t.tier, COALESCE(SUM(r.tokens), 0), COALESCE(SUM(r.tool_calls), 0), COUNT(*) \
             FROM agent_runs r JOIN tasks t ON t.id = r.task_id \
             WHERE t.tier IS NOT NULL \
             GROUP BY t.tier ORDER BY t.tier",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(UsageTotal {
                    name: r.get(0)?,
                    tokens: r.get(1)?,
                    tool_calls: r.get(2)?,
                    runs: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// `(task id, created_at)` for every task — the completed/cancelled
    /// page's date-range filter.
    pub fn task_created_ats(&self) -> Result<Vec<(u64, String)>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare("SELECT id, created_at FROM tasks ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?.max(0) as u64, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Tasks carrying at least one `OutcomeRegression` event — the Q10
    /// outcome-regressed flag on the completed/cancelled page (a Merged row
    /// whose outcome packet fired).
    pub fn outcome_regressed_tasks(&self) -> Result<Vec<u64>, StoreError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT task_id FROM task_events \
             WHERE event LIKE '%\"type\":\"outcome_regression\"%'",
        )?;
        let rows = stmt
            .query_map([], |r| Ok(r.get::<_, i64>(0)?.max(0) as u64))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use factory_core::event::TaskEvent;
    use factory_core::repo::parse_registry;
    use factory_core::tier::RiskTier;

    const REGISTRY: &str = r#"
[settings]
self_modification = true
max_parallel_tasks = 4

[[repos]]
name = "testrepo"
github = { owner = "t", repo = "r" }
checkout = "/src/r"
base_branch = "master"
runner_image = "img"
checks = ["true"]
protected_paths = []
env_allowlist = []
worktrees_root = "/wt"
required_checks = ["ci"]
reviewers = ["correctness"]
registries = ["crates.io"]
egress_allow = []
secrets = []
outcome_watch_days = 7
verification_overhead_ratio_max = 3.0
"#;

    struct TempDb(std::path::PathBuf);
    impl TempDb {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "factory-metrics-{tag}-{}-{n}.sqlite3",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            TempDb(path)
        }
        fn open(&self) -> Store {
            Store::open(&self.0).expect("open temp store")
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
            let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
        }
    }

    fn to_merged(store: &Store, id: u64, tier: RiskTier) {
        let sha = format!("sha{id}");
        let steps = [
            TaskEvent::PlanningStarted {
                run_id: format!("p{id}"),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: format!("h{id}"),
                tier,
            },
            TaskEvent::PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            TaskEvent::WorktreeCreated {
                path: format!("/w{id}"),
            },
            TaskEvent::ImplementationStarted {
                run_id: format!("i{id}"),
            },
            // The merge walk follows the same path the CLI's merge probe
            // uses: PR → CI → review round → consolidated → merged.
            TaskEvent::PrCreated {
                pr_number: 100 + id,
                head_sha: sha.clone(),
            },
            TaskEvent::CiStarted {
                head_sha: sha.clone(),
            },
            TaskEvent::ReviewStarted {
                head_sha: sha.clone(),
            },
            TaskEvent::FindingsConsolidated {
                head_sha: sha.clone(),
                blocking: 0,
            },
            TaskEvent::Merged { sha },
        ];
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store.record(id, ev, &format!("m-{id}-{i}")).unwrap(),
                "step {i}"
            );
        }
    }

    /// The aggregate equals the underlying store methods with the same
    /// threshold-consensus inputs, and the additive reads answer their
    /// fixtures.
    #[test]
    fn aggregate_equals_store_methods_and_additive_reads() {
        let db = TempDb::new("aggregate");
        let store = db.open();
        let repos = parse_registry(REGISTRY).unwrap();
        let id1 = store.create_task("merged clean", "testrepo").unwrap();
        to_merged(&store, id1, RiskTier::Tier2);
        // Regression packet on the merged row (the outcome-regressed flag).
        store
            .record(
                id1,
                &TaskEvent::OutcomeRegression {
                    observed_sha: "beef".into(),
                    summary: "reverted".into(),
                    kind: None,
                },
                &format!("outcome-{id1}-beef"),
            )
            .unwrap();
        let id2 = store.create_task("drifted", "testrepo").unwrap();
        // Drift is an Implementing-state event: walk the task that far first.
        let to_impl = [
            TaskEvent::PlanningStarted {
                run_id: format!("p{id2}"),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: format!("h{id2}"),
                tier: RiskTier::Tier2,
            },
            TaskEvent::PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            TaskEvent::WorktreeCreated {
                path: format!("/w{id2}"),
            },
            TaskEvent::ImplementationStarted {
                run_id: format!("i{id2}"),
            },
        ];
        for (i, ev) in to_impl.iter().enumerate() {
            assert!(
                store.record(id2, ev, &format!("d-{id2}-{i}")).unwrap(),
                "drift walk step {i}"
            );
        }
        store
            .record(
                id2,
                &TaskEvent::ScopeDriftDetected {
                    paths: vec!["src/x.rs".into()],
                },
                &format!("drift-{id2}"),
            )
            .unwrap();
        // Overhead runs: verification-heavy on Tier2.
        store.start_run(id2, "r-planner", 1, "planner").unwrap();
        store
            .finish_run(
                "r-planner",
                crate::RunStatusName::Completed,
                None,
                None,
                Some(900),
                None,
            )
            .unwrap();
        store.start_run(id2, "r-impl", 1, "implementer").unwrap();
        store
            .finish_run(
                "r-impl",
                crate::RunStatusName::Completed,
                None,
                None,
                Some(200),
                None,
            )
            .unwrap();
        // An escalation on the non-terminal row + a stop request.
        store.write_escalation(id2, "loop_cap", "spinning").unwrap();
        store.request_stop(false).unwrap();

        let rows = store.all_tasks().unwrap();
        let now = Utc::now();
        let agg = StatusAggregate::compute(&store, &rows, &repos, now).unwrap();

        // Outcome block == outcome_stats + the consensus rule.
        let (m, r) = store.outcome_stats().unwrap();
        assert_eq!(agg.outcome.merged, m);
        assert_eq!(agg.outcome.regressed, r);
        assert_eq!(agg.outcome.watched_days, 7);
        // Merged week == merged_counts_since over the same window.
        let since = now - TimeDelta::try_days(MERGED_WINDOW_DAYS).unwrap();
        assert_eq!(
            agg.merged.per_repo,
            store.merged_counts_since(since).unwrap()
        );
        assert_eq!(agg.merged.total, 1);
        assert_eq!(agg.merged.target_in_window, 3);
        // Drift == drift_stats.
        assert_eq!(agg.drift, store.drift_stats().unwrap());
        // Overhead == overhead_stats + the knob consensus (3.0) + the alert.
        let raw = store.overhead_stats().unwrap();
        assert_eq!(agg.overhead.len(), raw.len());
        for (row, (tier, v, i)) in agg.overhead.iter().zip(&raw) {
            assert_eq!(&row.tier, tier);
            assert_eq!(row.verification, *v);
            assert_eq!(row.implementation, *i);
            assert_eq!(row.threshold, 3.0);
            if *i != 0 {
                assert_eq!(row.ratio, *v as f64 / *i as f64);
                assert_eq!(row.alert, row.ratio > row.threshold);
            }
        }
        assert!(agg.overhead.iter().any(|o| o.alert), "900/200 = 4.5 > 3.0");

        // Additive reads.
        let open = store.open_escalations().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].task_id, id2);
        assert_eq!(open[0].reason, "loop_cap");
        // The merged row's escalation would be terminal-excluded; id2 is open.
        assert_eq!(store.stop_request_peek().unwrap(), Some(false));
        let roles = store.role_usage_totals().unwrap();
        assert!(roles.iter().any(|u| u.name == "planner" && u.tokens == 900));
        let tiers = store.tier_usage_totals().unwrap();
        assert!(tiers.iter().any(|u| u.name == "Tier2" && u.tokens == 1100));
        let created = store.task_created_ats().unwrap();
        assert_eq!(created.len(), 2);
        let regressed = store.outcome_regressed_tasks().unwrap();
        assert_eq!(regressed, vec![id1]);
        // The peek does NOT consume: a second peek still answers.
        assert_eq!(store.stop_request_peek().unwrap(), Some(false));
        assert_eq!(store.take_stop().unwrap(), Some(false));
        assert_eq!(store.stop_request_peek().unwrap(), None);
    }
}
