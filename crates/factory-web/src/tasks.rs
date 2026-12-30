//! Task list/detail/action handlers (spec §2-§3, Q7, Q10).
//!
//! Actions ride the EXACT CLI sequences: same store methods, same dedup
//! keys, `factory_core::state::apply` is the only transition path — an
//! illegal transition comes back 409 with nothing written. The one documented
//! divergence: `cancel` does NOT reap the worktree (the web has no
//! docker/git surface; CLI `factory cancel` owns reaping — docs/web-ui.md).

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use factory_core::event::TaskEvent;
use factory_core::finding::FindingClass;
use factory_core::repo::{find, RepoConfig};
use factory_core::state::{reconciliation_verbs, TaskState};
use factory_store::{Store, StoreError, TaskRow};
use serde_json::{json, Value};

use crate::api::{actor_for, effective_repos, store_error, WebState};
use crate::server::{Request, Response};

/// The 8 non-terminal active states the "current" view renders (spec §2).
const CURRENT_STATES: [TaskState; 8] = [
    TaskState::Received,
    TaskState::Planning,
    TaskState::Approved,
    TaskState::Implementing,
    TaskState::PrOpen,
    TaskState::ChecksAndReview,
    TaskState::AwaitingMerge,
    TaskState::HumanTakeover,
];

/// The human-actionable subset, visually separated (spec §2; AwaitingMerge
/// also appears in current).
const PENDING_STATES: [TaskState; 4] = [
    TaskState::AwaitingPlanApproval,
    TaskState::AwaitingAnswer,
    TaskState::Escalated,
    TaskState::AwaitingMerge,
];

/// Terminal states (spec §3, Q10): one filtered page.
const TERMINAL_STATES: [TaskState; 3] =
    [TaskState::Merged, TaskState::Cancelled, TaskState::Rejected];

fn state_name(s: TaskState) -> String {
    // TaskState is a unit-variant enum with no Display; Debug is the
    // one-word name (the same convention the status table uses).
    format!("{s:?}")
}

pub fn list(state: &WebState, req: &Request) -> Response {
    let store = &state.store;
    let view = req.query_str("view").unwrap_or("current");
    let wanted: Vec<TaskState> = match view {
        "current" => CURRENT_STATES.to_vec(),
        "pending" => PENDING_STATES.to_vec(),
        "terminal" => TERMINAL_STATES.to_vec(),
        _ => return Response::error(400, "view must be one of: current, pending, terminal"),
    };
    let rows = match store.all_tasks() {
        Ok(r) => r,
        Err(e) => return store_error(&e),
    };
    let repo_filter = req.query_str("repo");
    let tier_filter = req.query_str("tier").map(|t| t.to_lowercase());
    let from = req.query_str("from");
    let to = req.query_str("to");
    let q = req.query_str("q").map(|s| s.to_lowercase());
    let regressed_only = req
        .query_str("regressed")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    let regressed: BTreeSet<u64> = store
        .outcome_regressed_tasks()
        .unwrap_or_default()
        .into_iter()
        .collect();
    // The date filter reads `tasks.created_at` (one read, prefix compare).
    let created: Vec<(u64, String)> = if from.is_some() || to.is_some() {
        store.task_created_ats().unwrap_or_default()
    } else {
        Vec::new()
    };
    let repos = effective_repos(state);
    let now = Utc::now();
    let mut out = Vec::new();
    for row in rows {
        if !wanted.contains(&row.state) {
            continue;
        }
        if let Some(rf) = repo_filter {
            if row.repo != rf {
                continue;
            }
        }
        if let Some(tf) = &tier_filter {
            let matches = row.tier.as_deref().is_some_and(|t| t.to_lowercase() == *tf);
            if !matches {
                continue;
            }
        }
        if from.is_some() || to.is_some() {
            let created_at = created
                .iter()
                .find(|(id, _)| *id == row.id)
                .map(|(_, c)| c.clone())
                .unwrap_or_default();
            let day: String = created_at.chars().take(10).collect();
            if let Some(f) = from {
                if day.as_str() < f {
                    continue;
                }
            }
            if let Some(t) = to {
                if day.as_str() > t {
                    continue;
                }
            }
        }
        if regressed_only && !regressed.contains(&row.id) {
            continue;
        }
        if let Some(q) = &q {
            let prompt = store.task_prompt(row.id).unwrap_or_default();
            let pr = row.pr_url.clone().unwrap_or_default();
            if !prompt.to_lowercase().contains(q) && !pr.to_lowercase().contains(q) {
                continue;
            }
        }
        out.push(task_row_json(store, &repos, &row, &regressed, now));
    }
    Response::json(200, &json!({ "view": view, "tasks": out }))
}

/// One board row: id, repo, tier, state + age-in-state, head SHA short, CI
/// green?, reviewers approved?, blocking findings, merge_ready, PR link (the
/// spec §2 row fields). The gate inputs are the same ones `print_gate` feeds
/// `readiness` (8A §3): unregistered repo or no head → nulls, never guesses.
fn task_row_json(
    store: &Store,
    repos: &[RepoConfig],
    row: &TaskRow,
    regressed: &BTreeSet<u64>,
    now: DateTime<Utc>,
) -> Value {
    let log = store.replay(row.id).unwrap_or_default();
    let state_age_secs = log
        .last()
        .map(|r| (now - r.at).num_seconds().max(0))
        .unwrap_or(0);
    let head = store.latest_head(row.id).ok().flatten();
    let mut head_sha = None;
    let mut ci_green = None;
    let mut reviewers_approved = None;
    let mut blocking = None;
    let mut merge_ready = None;
    if let (Some((_pr, sha)), Some(cfg)) = (&head, find(repos, &row.repo)) {
        head_sha = Some(sha[..sha.len().min(12)].to_string());
        let rollup = store.ci_rollup(row.id, sha, &cfg.required_checks).ok();
        ci_green = rollup.as_ref().map(|r| r.green);
        // Tier 1 runs only the first reviewer (8A §6, the print_gate rule).
        let tier1 = row
            .tier
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("tier1"));
        let roles: &[String] = match (tier1, cfg.reviewers.split_first()) {
            (true, Some((first, _))) => std::slice::from_ref(first),
            (true, None) => &[],
            (false, _) => &cfg.reviewers,
        };
        reviewers_approved = store.reviewers_approved(row.id, sha, roles).ok();
        blocking = store.open_blocking_count(row.id, sha).ok();
        let acks = store.pending_security_escalations(row.id).unwrap_or(0);
        let plan_ok = !matches!(
            row.state,
            TaskState::Received | TaskState::Planning | TaskState::AwaitingPlanApproval
        );
        let ci_ok = rollup
            .as_ref()
            .map(|r| r.green && !r.pending && r.failed.is_empty() && r.missing.is_empty())
            .unwrap_or(false);
        merge_ready = Some(
            factory_verify::readiness(
                sha.clone(),
                plan_ok,
                ci_ok,
                reviewers_approved.unwrap_or(false),
                blocking.unwrap_or(0),
                acks,
            )
            .ready(),
        );
    }
    json!({
        "id": row.id,
        "repo": row.repo,
        "tier": row.tier,
        "state": state_name(row.state),
        "state_age_secs": state_age_secs,
        "head_sha": head_sha,
        "ci_green": ci_green,
        "reviewers_approved": reviewers_approved,
        "blocking_findings": blocking,
        "merge_ready": merge_ready,
        "pr_url": row.pr_url,
        "regressed": regressed.contains(&row.id),
    })
}

pub fn detail(state: &WebState, id: u64) -> Response {
    let store = &state.store;
    let rows = match store.all_tasks() {
        Ok(r) => r,
        Err(e) => return store_error(&e),
    };
    let Some(row) = rows.into_iter().find(|r| r.id == id) else {
        return Response::error(404, &format!("no task {id}"));
    };
    let projection = store.project(id).ok();
    let log = store.replay(id).unwrap_or_default();
    let timeline: Vec<Value> = log
        .iter()
        .map(|r| {
            json!({
                "seq": r.seq,
                "at": r.at.to_rfc3339(),
                "dedup_key": r.dedup_key,
                "event": serde_json::to_value(&r.event).unwrap_or(Value::Null),
            })
        })
        .collect();
    let outcome_packets: Vec<Value> = log
        .iter()
        .filter_map(|r| match &r.event {
            TaskEvent::OutcomeRegression {
                observed_sha,
                summary,
                kind,
            } => Some(json!({
                "observed_sha": observed_sha,
                "summary": summary,
                "kind": kind,
                "at": r.at.to_rfc3339(),
            })),
            _ => None,
        })
        .collect();
    let plans: Vec<Value> = store
        .plan_versions(id)
        .unwrap_or_default()
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "hash": p.hash,
                "body": p.body,
                "tier": p.tier,
                "scope_paths": p.scope_paths,
                "protected_path_decls": p.protected_path_decls,
            })
        })
        .collect();
    let approved = store.approved_plan_version(id).ok().flatten();
    let findings: Vec<Value> = store
        .findings_all(id)
        .unwrap_or_default()
        .iter()
        .map(|(fid, head_sha, f)| {
            json!({
                "id": fid,
                "head_sha": head_sha,
                "reviewer": f.reviewer,
                "file": f.file,
                "line": f.line,
                "severity": serde_json::to_value(f.severity).unwrap_or(Value::Null),
                "class": serde_json::to_value(f.class).unwrap_or(Value::Null),
                "rationale": f.rationale,
                "suggested_fix": f.suggested_fix,
            })
        })
        .collect();
    let verdicts: Vec<Value> = store
        .verdicts_for(id)
        .unwrap_or_default()
        .iter()
        .map(|(reviewer, head_sha, ok)| {
            json!({ "reviewer": reviewer, "head_sha": head_sha, "approved": ok })
        })
        .collect();
    let escalations: Vec<Value> = store
        .escalations_for(id)
        .unwrap_or_default()
        .iter()
        .map(|(reason, summary)| json!({ "reason": reason, "summary": summary }))
        .collect();
    let latest_escalation = store.latest_escalation(id).ok().flatten();
    let runs: Vec<Value> = store
        .runs_for(id)
        .unwrap_or_default()
        .iter()
        .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
        .collect();
    let answers: Vec<Value> = store
        .task_answers(id)
        .unwrap_or_default()
        .iter()
        .map(|(question, answer)| json!({ "question": question, "answer": answer }))
        .collect();
    let pending_sec = store.pending_security_escalations(id).unwrap_or(0);
    let pending_plan = store.latest_unapproved_plan(id).ok().flatten();

    // The verbs a human can ACTUALLY act from this state — derived from the
    // same transition matrix `apply` enforces (`reconciliation_verbs`), plus
    // the store-state verbs (approve needs a pending plan, answer needs a
    // parked question, the escalate pair needs Escalated, ack needs pending
    // security escalations). Terminal rows drop the terminal-illegal cancel.
    let mut verbs: Vec<String> = Vec::new();
    if let Some(t) = &projection {
        for v in reconciliation_verbs(t) {
            if row.state.is_terminal() && v == "cancel" {
                continue;
            }
            // Escalated: `reconciliation_verbs` emits the TUI names
            // "resume"/"abandon" for the escalation pair; this endpoint's
            // verbs are `escalate_resume`/`escalate_abandon` (pushed below)
            // — a bare "resume" here would send AgentResume, which the
            // matrix refuses from Escalated (409), and "abandon" is not a
            // web verb at all.
            if row.state == TaskState::Escalated && (v == "resume" || v == "abandon") {
                continue;
            }
            // The CLI and the action endpoint both refuse a headless merge
            // confirm; do not advertise it as an immediately actionable button.
            if v == "merge-confirm" && store.latest_head(id).ok().flatten().is_none() {
                continue;
            }
            verbs.push(v.to_string());
        }
    }
    if pending_plan.is_some() {
        verbs.push("approve".to_string());
    }
    if row.state == TaskState::AwaitingAnswer {
        verbs.push("answer".to_string());
    }
    if row.state == TaskState::Escalated {
        verbs.push("escalate_resume".to_string());
        verbs.push("escalate_abandon".to_string());
    }
    if pending_sec > 0 {
        verbs.push("ack_security".to_string());
    }

    Response::json(
        200,
        &json!({
            "row": task_row_json(store, &effective_repos(state), &row, &BTreeSet::new(), Utc::now()),
            "prompt": store.task_prompt(id).unwrap_or_default(),
            "plans": plans,
            "approved_plan": approved.map(|p| json!({
                "id": p.id, "hash": p.hash, "tier": p.tier,
            })),
            "findings": findings,
            "verdicts": verdicts,
            "escalations": escalations,
            "latest_escalation": latest_escalation,
            "outcome_packets": outcome_packets,
            "runs": runs,
            "answers": answers,
            "timeline": timeline,
            "verbs": verbs,
            "pending_security_escalations": pending_sec,
        }),
    )
}

/// POST /api/tasks/{id}/actions — `{verb, text?, finding_id?}`. Every write
/// rides the existing transactional store methods; illegal transitions are
/// `StoreError::Transition` → 409 with nothing written. Dedup keys are the
/// CLI's, verbatim (task-pinned where the CLI pins them, rfc3339-suffixed
/// where the CLI suffixes).
pub fn action(state: &WebState, req: &Request, id: u64) -> Response {
    let store = &state.store;
    let actor = actor_for(state, req);
    let body: Value = req
        .body_str()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let verb = body.get("verb").and_then(|v| v.as_str()).unwrap_or("");
    let text = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let finding_id = body.get("finding_id").and_then(|v| v.as_i64());
    match verb {
        "approve" => match store.approve_plan(id, &actor) {
            Ok(true) => Response::json(200, &json!({ "ok": true, "approved": true })),
            Ok(false) => Response::json(
                200,
                &json!({ "ok": true, "approved": false, "message": "nothing pending" }),
            ),
            Err(e) => store_error(&e),
        },
        "answer" => {
            if text.trim().is_empty() {
                return Response::error(400, "answer requires non-empty text");
            }
            // The CLI's exact sequence (cmd_answer): persist the text, then
            // the Answered event with the rfc3339 dedup key.
            if let Err(e) = store.record_task_answer(id, "", text, &actor) {
                return store_error(&e);
            }
            let dedup = format!("answer:{id}:{}", Utc::now().to_rfc3339());
            match store.record(
                id,
                &TaskEvent::Answered {
                    actor: actor.clone(),
                },
                &dedup,
            ) {
                Ok(recorded) => Response::json(
                    200,
                    &json!({ "ok": true, "recorded": recorded, "dedup_key": dedup }),
                ),
                Err(e) => store_error(&e),
            }
        }
        // Merge confirmation uses the CLI's terminal/head prechecks before
        // recording the same human act; the daemon verifies the head later.
        "merge-confirm" => {
            let projection = match store.project(id) {
                Ok(task) => task,
                Err(e) => return store_error(&e),
            };
            if projection.state.is_terminal() {
                return Response::error(
                    409,
                    &format!(
                        "merge confirmation refused — row is terminal ({:?})",
                        projection.state
                    ),
                );
            }
            let Some((pr_number, head)) = (match store.latest_head(id) {
                Ok(head) => head,
                Err(e) => return store_error(&e),
            }) else {
                return Response::error(409, "no recorded PR head — nothing to reconcile");
            };
            let dedup = format!("merge_confirm:{id}:{}", Utc::now().to_rfc3339());
            match store.record(id, &TaskEvent::PrMergedConfirmed { actor }, &dedup) {
                Ok(recorded) => Response::json(
                    200,
                    &json!({
                        "ok": true, "recorded": recorded, "dedup_key": dedup,
                        "pr_number": pr_number, "head": head,
                        "message": "daemon verifies the recorded head on the next observe"
                    }),
                ),
                Err(e) => store_error(&e),
            }
        }
        // The web cancel does NOT reap the worktree: the web has no
        // docker/git surface; CLI `factory cancel` owns the cleanup
        // (docs/web-ui.md, documented divergence).
        "cancel" => record_verb(
            store,
            id,
            &TaskEvent::CancelRequested,
            &format!("cancel:{id}"),
        ),
        "takeover" => record_verb(
            store,
            id,
            &TaskEvent::HumanTakeover,
            &format!("takeover:{id}"),
        ),
        "resume" => record_verb(store, id, &TaskEvent::AgentResume, &format!("resume:{id}")),
        "escalate_resume" => record_verb(
            store,
            id,
            &TaskEvent::EscalationResume,
            &format!("escalate:{id}:{}", Utc::now().to_rfc3339()),
        ),
        "escalate_abandon" => record_verb(
            store,
            id,
            &TaskEvent::EscalationAbandon,
            &format!("escalate:{id}:{}", Utc::now().to_rfc3339()),
        ),
        "ack_security" => {
            // cmd_ack's exact path: ack the pending escalations, then resume
            // an Escalated task from the state it parked in (the resume count
            // pins the dedup key, `m3:resume:{id}:{n+1}`).
            let acked = match store.ack_security_escalations(id, &actor) {
                Ok(n) => n,
                Err(e) => return store_error(&e),
            };
            let mut resumed = false;
            let mut anomaly = None;
            if acked > 0 {
                let st = store.project(id).ok().map(|t| t.state);
                if st == Some(TaskState::Escalated) {
                    let resumes = store
                        .replay(id)
                        .map(|log| {
                            log.iter()
                                .filter(|r| matches!(r.event, TaskEvent::EscalationResume))
                                .count()
                        })
                        .unwrap_or(0);
                    let dedup = format!("m3:resume:{id}:{}", resumes + 1);
                    match store.record(id, &TaskEvent::EscalationResume, &dedup) {
                        Ok(r) => resumed = r,
                        // A rejected transition is the projection disagreeing
                        // with us, not a fault: the ack already committed.
                        Err(StoreError::Transition(e)) => anomaly = Some(e.to_string()),
                        Err(e) => return store_error(&e),
                    }
                }
            }
            Response::json(
                200,
                &json!({ "ok": true, "acked": acked, "resumed": resumed, "anomaly": anomaly }),
            )
        }
        "finding_override" => {
            let Some(fid) = finding_id else {
                return Response::error(400, "finding_override requires finding_id");
            };
            match store.reclassify_finding(fid, FindingClass::FalsePositive, &actor) {
                Ok(changed) => Response::json(200, &json!({ "ok": true, "reclassified": changed })),
                Err(e) => store_error(&e),
            }
        }
        other => Response::error(400, &format!("unknown verb: {other}")),
    }
}

fn record_verb(store: &Store, id: u64, event: &TaskEvent, dedup: &str) -> Response {
    match store.record(id, event, dedup) {
        Ok(recorded) => Response::json(
            200,
            &json!({ "ok": true, "recorded": recorded, "dedup_key": dedup }),
        ),
        Err(e) => store_error(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(verb: &str) -> Request {
        Request {
            method: "POST".into(),
            path: String::new(),
            query: std::collections::BTreeMap::new(),
            headers: Vec::new(),
            body: serde_json::to_vec(&json!({ "verb": verb })).unwrap(),
        }
    }

    fn seed_with_head(store: &Store) -> u64 {
        let id = store.create_task("web merge", "factory").unwrap();
        let events = [
            TaskEvent::PlanningStarted {
                run_id: "p1".into(),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: "h1".into(),
                tier: factory_core::tier::RiskTier::Tier2,
            },
            TaskEvent::PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            TaskEvent::ImplementationStarted {
                run_id: "i1".into(),
            },
            TaskEvent::PrCreated {
                pr_number: 7,
                head_sha: "a".repeat(40),
            },
            TaskEvent::Escalated {
                reason: factory_core::event::EscalationReason::FactoryMergeGuard,
            },
        ];
        for (i, event) in events.iter().enumerate() {
            store.record(id, event, &format!("web-seed-{i}")).unwrap();
        }
        id
    }

    #[test]
    fn merge_confirm_action_records_and_refuses_without_writes() {
        let path = std::env::temp_dir().join(format!(
            "factory-web-merge-confirm-{}.sqlite3",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).unwrap();
        let state = WebState {
            store: store.clone(),
            config: None,
            checkout: std::path::PathBuf::from("/tmp"),
            actor_header: "x-actor".into(),
        };
        let id = seed_with_head(&store);
        let response = action(&state, &request("merge-confirm"), id);
        assert_eq!(response.status, 200);
        assert_eq!(store.project(id).unwrap().state, TaskState::AwaitingMerge);

        let headless = store.create_task("headless", "factory").unwrap();
        let before = store.replay(headless).unwrap().len();
        let response = action(&state, &request("merge-confirm"), headless);
        assert_eq!(response.status, 409);
        assert_eq!(store.replay(headless).unwrap().len(), before);

        let terminal = store.create_task("terminal", "factory").unwrap();
        store
            .record(terminal, &TaskEvent::CancelRequested, "cancel:terminal")
            .unwrap();
        let before = store.replay(terminal).unwrap().len();
        let response = action(&state, &request("merge-confirm"), terminal);
        assert_eq!(response.status, 409);
        assert_eq!(store.replay(terminal).unwrap().len(), before);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }
}
