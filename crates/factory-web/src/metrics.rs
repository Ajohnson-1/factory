//! The metrics dashboard block: the shared [`StatusAggregate`] (the same
//! numbers `factory status` prints — structural equality, not duplicated
//! logic) + usage + judge + escalations. Every block carries its source
//! query/window label (spec §1).

use factory_core::repo::{find, DEFAULT_DRIFT_WARN_THRESHOLD};
use serde_json::{json, Value};

use crate::api::{effective_repos, store_error, WebState};
use crate::server::Response;

pub fn dashboard(state: &WebState) -> Response {
    let store = &state.store;
    let rows = store.all_tasks().unwrap_or_default();
    let repos = effective_repos(state);
    let now = chrono::Utc::now();
    let agg = match factory_store::metrics::StatusAggregate::compute(store, &rows, &repos, now) {
        Ok(a) => a,
        Err(e) => return store_error(&e),
    };
    let per_repo: Vec<Value> = agg
        .merged
        .per_repo
        .iter()
        .map(|(repo, n)| json!({ "repo": repo, "merged": n }))
        .collect();
    // Drift vs each repo's `drift_warn_threshold` (the A2 sensor rule:
    // at-or-above warns; the threshold source names where the knob lives).
    let drift: Vec<Value> = agg
        .drift
        .iter()
        .filter(|(_, _, total)| *total > 0)
        .map(|(repo, drifted, total)| {
            let cfg = find(&repos, repo);
            let threshold = cfg
                .map(|c| c.drift_warn_threshold())
                .unwrap_or(DEFAULT_DRIFT_WARN_THRESHOLD);
            let rate = *drifted as f64 / *total as f64;
            json!({
                "repo": repo,
                "drifted": drifted,
                "total": total,
                "rate": rate,
                "threshold": threshold,
                "warn": rate >= threshold,
                "threshold_source": cfg.map(|c| c.drift_warn_threshold_source()).unwrap_or("no registry entry"),
            })
        })
        .collect();
    // Overhead vs the resolved per-tier ceiling (the aggregate's consensus
    // rule); a tier with no implementation tokens renders nothing.
    let overhead: Vec<Value> = agg
        .overhead
        .iter()
        .filter(|o| o.implementation != 0)
        .map(|o| {
            json!({
                "tier": o.tier,
                "verification_tokens": o.verification,
                "implementation_tokens": o.implementation,
                "ratio": o.ratio,
                "threshold": o.threshold,
                "alert": o.alert,
            })
        })
        .collect();
    let by_role = store.role_usage_totals().unwrap_or_default();
    let by_tier = store.tier_usage_totals().unwrap_or_default();
    let per_task: Vec<Value> = rows
        .iter()
        .map(|r| {
            let u = store.usage(r.id).ok();
            json!({
                "id": r.id,
                "repo": r.repo,
                "state": format!("{:?}", r.state),
                "tokens": u.as_ref().map(|u| u.tokens),
                "tool_calls": u.as_ref().map(|u| u.tool_calls),
                "agent_invocations": u.as_ref().map(|u| u.agent_invocations),
            })
        })
        .collect();
    let judge = crate::judge::summary(&state.checkout);
    let escalations = store.open_escalations().unwrap_or_default();
    let stop_requested = store.stop_request_peek().ok().flatten();
    Response::json(
        200,
        &json!({
            "as_of": now.to_rfc3339(),
            "throughput": {
                "source": "factory_store::Store::merged_counts_since (Merged event timestamps)",
                "window_days": agg.merged.window_days,
                "total": agg.merged.total,
                "target_in_window": agg.merged.target_in_window,
                "per_repo": per_repo,
            },
            "outcomes": {
                "source": "factory_store::Store::outcome_stats",
                "watched_days": agg.outcome.watched_days,
                "merged": agg.outcome.merged,
                "regressed": agg.outcome.regressed,
            },
            "drift": {
                "source": "factory_store::Store::drift_stats vs registry drift_warn_threshold",
                "per_repo": drift,
            },
            "overhead": {
                "source": "factory_store::Store::overhead_stats vs registry verification_overhead_ratio_max",
                "rows": overhead,
            },
            "usage": {
                "source": "factory_store::Store::usage + agent_runs totals",
                "by_role": by_role,
                "by_tier": by_tier,
                "per_task": per_task,
            },
            "judge": judge,
            "escalations": {
                "source": "factory_store::Store::open_escalations + stop_request_peek (non-consuming latch peek)",
                "open": escalations,
                "stop_requested": stop_requested,
            },
        }),
    )
}
