//! Hermetic API tests (plan test strategy 9–13): an ephemeral-port server
//! against fixture stores — no docker, no network beyond localhost, no
//! fixture numbers in the endpoints under test (everything renders from the
//! store).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use factory_core::event::{EscalationReason, OutcomeRegressionKind, TaskEvent};
use factory_core::finding::{Finding, FindingClass, Severity};
use factory_core::repo::parse_registry;
use factory_core::tier::RiskTier;
use factory_store::{settings, Store};
use factory_web::{api, server};
use serde_json::{json, Value};

const REGISTRY: &str = r#"
[settings]
self_modification = false
max_parallel_tasks = 2

[[repos]]
name = "webrepo"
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
drift_warn_threshold = 0.4
verification_overhead_ratio_max = 3.0
spot_audit_every = 10
"#;

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("factory-web-test-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("eval")).unwrap();
        Fixture {
            db: dir.join("factory.sqlite3"),
            dir,
        }
    }
    fn store(&self) -> Store {
        Store::open(&self.db).expect("open fixture store")
    }
    fn registry(&self) -> PathBuf {
        let path = self.dir.join("repos.toml");
        std::fs::write(&path, REGISTRY).unwrap();
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn web_state(store: Store, fx: &Fixture) -> Arc<api::WebState> {
    Arc::new(api::WebState {
        store,
        config: Some(fx.registry()),
        checkout: fx.dir.clone(),
        actor_header: "x-forwarded-user".to_string(),
    })
}

/// The server on an ephemeral port; the thread runs for the process
/// lifetime (tests are one-shot).
fn spawn(st: Arc<api::WebState>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        server::serve(listener, Arc::new(move |req| api::handle(&st, req))).unwrap();
    });
    port
}

/// Minimal HTTP/1.1 client over std: send the raw request, read to EOF
/// (the server closes per `Connection: close`), split head/body.
fn http(port: u16, raw: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.write_all(raw.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_ref(), ""));
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .expect("status line")
        .parse()
        .expect("numeric status");
    let value = serde_json::from_str(body).unwrap_or(Value::Null);
    (status, value)
}

fn get(port: u16, path: &str) -> (u16, Value) {
    http(port, &format!("GET {path} HTTP/1.1\r\nHost: test\r\n\r\n"))
}

fn post(port: u16, path: &str, body: Value, header: Option<(&str, &str)>) -> (u16, Value) {
    let mut req =
        format!("POST {path} HTTP/1.1\r\nHost: test\r\nContent-Type: application/json\r\n");
    if let Some((k, v)) = header {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    let body_str = body.to_string();
    req.push_str(&format!(
        "Content-Length: {}\r\n\r\n{}",
        body_str.len(),
        body_str
    ));
    http(port, &req)
}

fn put(port: u16, path: &str, body: Value, header: Option<(&str, &str)>) -> (u16, Value) {
    let mut req =
        format!("PUT {path} HTTP/1.1\r\nHost: test\r\nContent-Type: application/json\r\n");
    if let Some((k, v)) = header {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    let body_str = body.to_string();
    req.push_str(&format!(
        "Content-Length: {}\r\n\r\n{}",
        body_str.len(),
        body_str
    ));
    http(port, &req)
}

fn record_all(store: &Store, id: u64, tag: &str, steps: &[TaskEvent]) {
    for (i, ev) in steps.iter().enumerate() {
        assert!(
            store.record(id, ev, &format!("{tag}-{id}-{i}")).unwrap(),
            "step {i}"
        );
    }
}

fn to_implementing(store: &Store, id: u64, tag: &str) {
    record_all(
        store,
        id,
        tag,
        &[
            TaskEvent::PlanningStarted {
                run_id: format!("p{id}"),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: format!("h{id}"),
                tier: RiskTier::Tier2,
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
        ],
    );
}

fn to_merged(store: &Store, id: u64, tag: &str) {
    to_implementing(store, id, tag);
    let sha = format!("sha{id}");
    record_all(
        store,
        id,
        &format!("{tag}-m"),
        &[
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
        ],
    );
}

/// AC1 (web side): the metrics endpoint serves the SAME StatusAggregate
/// `factory status` prints for the same store, and the judge block renders
/// the fixture report (or "no data" without one).
#[test]
fn metrics_endpoint_matches_status_aggregate_and_judge_block() {
    let fx = Fixture::new("metrics");
    let store = fx.store();
    let regressed_id = store.create_task("regressed merge", "webrepo").unwrap();
    to_merged(&store, regressed_id, "m1");
    store
        .record(
            regressed_id,
            &TaskEvent::OutcomeRegression {
                observed_sha: "beef123".into(),
                summary: "reverted".into(),
                kind: None,
            },
            &format!("outcome-{regressed_id}-beef123"),
        )
        .unwrap();
    let clean_id = store.create_task("clean merge", "webrepo").unwrap();
    to_merged(&store, clean_id, "m2");
    let open_id = store.create_task("open task", "webrepo").unwrap();
    to_implementing(&store, open_id, "m3");
    store
        .record(
            open_id,
            &TaskEvent::ScopeDriftDetected {
                paths: vec!["src/x.rs".into()],
            },
            &format!("drift-{open_id}"),
        )
        .unwrap();
    store.start_run(open_id, "r-planner", 1, "planner").unwrap();
    store
        .finish_run(
            "r-planner",
            factory_store::RunStatusName::Completed,
            None,
            None,
            Some(900),
            None,
        )
        .unwrap();
    store
        .start_run(open_id, "r-impl", 1, "implementer")
        .unwrap();
    store
        .finish_run(
            "r-impl",
            factory_store::RunStatusName::Completed,
            None,
            None,
            Some(200),
            None,
        )
        .unwrap();

    let st = web_state(store.clone(), &fx);
    let port = spawn(st.clone());

    let (status, body) = get(port, "/api/metrics");
    assert_eq!(status, 200);

    // Parity: the same aggregate the dashboard serves, computed here from
    // the same store + repos input.
    let rows = store.all_tasks().unwrap();
    let repos = api::effective_repos(&st);
    assert_eq!(repos.len(), 1, "the fixture registry resolves");
    let agg =
        factory_store::metrics::StatusAggregate::compute(&store, &rows, &repos, chrono::Utc::now())
            .unwrap();
    assert_eq!(body["throughput"]["total"], agg.merged.total);
    assert_eq!(
        body["throughput"]["target_in_window"],
        agg.merged.target_in_window
    );
    assert_eq!(body["outcomes"]["merged"], agg.outcome.merged);
    assert_eq!(body["outcomes"]["regressed"], agg.outcome.regressed);
    assert_eq!(body["outcomes"]["watched_days"], agg.outcome.watched_days);
    // Drift rows: per repo vs the registry threshold.
    let drift = body["drift"]["per_repo"].as_array().unwrap().clone();
    let expected_drift: Vec<_> = agg
        .drift
        .iter()
        .filter(|(_, _, total)| *total > 0)
        .collect();
    assert_eq!(drift.len(), expected_drift.len());
    for (row, expected) in drift.iter().zip(&expected_drift) {
        let (repo, drifted, total) = *expected;
        assert_eq!(row["repo"].as_str(), Some(repo.as_str()));
        assert_eq!(row["drifted"].as_u64(), Some(*drifted as u64));
        assert_eq!(row["total"].as_u64(), Some(*total as u64));
        assert_eq!(row["threshold"].as_f64(), Some(0.4));
    }
    // Overhead rows: the knob-consensus ceiling + the alert flag.
    let overhead = body["overhead"]["rows"].as_array().unwrap().clone();
    let expected_overhead: Vec<_> = agg
        .overhead
        .iter()
        .filter(|o| o.implementation != 0)
        .collect();
    assert_eq!(overhead.len(), expected_overhead.len());
    for (row, o) in overhead.iter().zip(&expected_overhead) {
        assert_eq!(row["tier"], o.tier);
        assert_eq!(row["verification_tokens"], o.verification);
        assert_eq!(row["implementation_tokens"], o.implementation);
        assert_eq!(row["threshold"], 3.0);
        assert_eq!(row["alert"], o.alert);
    }
    assert!(
        overhead.iter().any(|o| o["alert"] == true),
        "900/200 = 4.5 > 3.0"
    );
    // Usage.
    let roles = body["usage"]["by_role"].as_array().unwrap().clone();
    assert!(roles
        .iter()
        .any(|u| u["name"] == "planner" && u["tokens"] == 900));
    // Judge: no report yet → "no data", never invented numbers.
    assert_eq!(body["judge"]["available"], false);
    assert_eq!(body["judge"]["eval_scan"], Value::Null);
    // Escalations: none open, no stop request.
    assert_eq!(body["escalations"]["open"].as_array().unwrap().len(), 0);
    assert!(body["escalations"]["stop_requested"].is_null());

    // The judge block with a fixture report.
    std::fs::write(
        fx.dir
            .join("eval")
            .join("judge-report-20261216T000000Z.tsv"),
        "task_id\trepo\ttier\tstate\tquality\tplan_accuracy\tregression_risk\tverdict\trationale\n\
         1\twebrepo\tTier2\tMerged\t4\t3\t1\tship\topenjev scored this row\n",
    )
    .unwrap();
    let (status, body) = get(port, "/api/metrics");
    assert_eq!(status, 200);
    assert_eq!(body["judge"]["available"], true);
    assert_eq!(body["judge"]["rows"], 1);
    assert_eq!(body["judge"]["mean_quality"], 4.0);
    assert_eq!(body["judge"]["model"], "openjev");
    assert_eq!(body["judge"]["verdicts"]["ship"], 1);
}

/// Spec §2-§3, Q10: the three list views return the right rows, and the
/// completed page's filters (repo/tier/date/regressed/text) work.
#[test]
fn task_list_views_and_terminal_filters() {
    let fx = Fixture::new("lists");
    let store = fx.store();
    // A: merged + regressed; B: merged clean (unregistered repo); C: pending
    // plan; D: fresh (current).
    let a = store.create_task("fix the widget", "webrepo").unwrap();
    to_merged(&store, a, "l1");
    store
        .record(
            a,
            &TaskEvent::OutcomeRegression {
                observed_sha: "beef456".into(),
                summary: "reverted".into(),
                kind: Some(OutcomeRegressionKind::Revert),
            },
            &format!("outcome-{a}-beef456"),
        )
        .unwrap();
    let b = store.create_task("polish the docs", "ghost").unwrap();
    to_merged(&store, b, "l2");
    let c = store.create_task("pending plan", "webrepo").unwrap();
    store
        .insert_plan_version(c, "hashc", "body", RiskTier::Tier1, &[], &[], &[])
        .unwrap();
    record_all(
        &store,
        c,
        "l3",
        &[
            TaskEvent::PlanningStarted {
                run_id: "pc".into(),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: "hashc".into(),
                tier: RiskTier::Tier1,
            },
        ],
    );
    let d = store.create_task("fresh task", "webrepo").unwrap();

    let st = web_state(store.clone(), &fx);
    let port = spawn(st);
    let ids = |v: Value| -> Vec<u64> {
        v["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_u64().unwrap())
            .collect()
    };

    let (_, current) = get(port, "/api/tasks?view=current");
    let current_ids = ids(current);
    assert!(current_ids.contains(&d));
    assert!(!current_ids.contains(&a) && !current_ids.contains(&b));
    assert!(!current_ids.contains(&c), "pending states are not current");

    let (_, pending) = get(port, "/api/tasks?view=pending");
    assert_eq!(ids(pending), vec![c]);

    let (_, terminal) = get(port, "/api/tasks?view=terminal");
    let mut terminal_ids = ids(terminal);
    terminal_ids.sort_unstable();
    let mut expected = vec![a, b];
    expected.sort_unstable();
    assert_eq!(terminal_ids, expected);

    // Filters.
    let (_, regressed) = get(port, "/api/tasks?view=terminal&regressed=true");
    assert_eq!(ids(regressed), vec![a]);
    let (_, by_repo) = get(port, "/api/tasks?view=terminal&repo=ghost");
    assert_eq!(ids(by_repo), vec![b]);
    let (_, by_q) = get(port, "/api/tasks?view=terminal&q=widget");
    assert_eq!(ids(by_q), vec![a]);
    let (_, future) = get(port, "/api/tasks?view=terminal&from=2999-01-01");
    assert!(ids(future).is_empty());
    let (_, past) = get(
        port,
        "/api/tasks?view=terminal&from=2000-01-01&to=2999-01-01",
    );
    assert_eq!(ids(past).len(), 2);
    let (_, tier1) = get(port, "/api/tasks?view=terminal&tier=Tier1");
    assert!(ids(tier1).is_empty(), "both merged tasks are Tier2");
    let (_, tier2) = get(port, "/api/tasks?view=terminal&tier=tier2");
    assert_eq!(ids(tier2).len(), 2, "the tier filter is case-insensitive");
    let (status, _) = get(port, "/api/tasks?view=bogus");
    assert_eq!(status, 400);

    // Detail: timeline, plans, verbs (terminal rows carry no cancel).
    let (_, detail) = get(port, &format!("/api/tasks/{a}"));
    assert_eq!(detail["row"]["id"], a);
    assert!(!detail["timeline"].as_array().unwrap().is_empty());
    let packets = detail["outcome_packets"].as_array().unwrap();
    assert_eq!(packets.len(), 1);
    // P3 review round 1: the structured regression `kind` must survive the
    // detail endpoint (it was dropped via `..`). A real kind serializes to
    // its snake_case tag; a dropped key reads as Value::Null, which this
    // assertion cannot be faked by.
    assert_eq!(packets[0]["kind"].as_str(), Some("revert"));
    assert_eq!(packets[0]["observed_sha"].as_str(), Some("beef456"));
    let verbs: Vec<String> = detail["verbs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(
        !verbs.contains(&"cancel".to_string()),
        "terminal: no cancel"
    );
    let (_, detail_d) = get(port, &format!("/api/tasks/{d}"));
    let verbs_d: Vec<String> = detail_d["verbs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(verbs_d.contains(&"cancel".to_string()));
    let (status, _) = get(port, "/api/tasks/999999");
    assert_eq!(status, 404);
}

/// Q7: every verb appends the CLI's event + dedup key; illegal transitions
/// are 409 with nothing written; the actor rides the identity header, else
/// `web`.
#[test]
fn action_verbs_append_cli_identical_events_and_reject_illegal() {
    let fx = Fixture::new("actions");
    let store = fx.store();
    let st = web_state(store.clone(), &fx);
    let port = spawn(st);
    let act = |id: u64, body: Value, header| {
        post(port, &format!("/api/tasks/{id}/actions"), body, header)
    };

    // takeover/resume on an Implementing task: task-pinned dedup keys.
    let id = store.create_task("takeover target", "webrepo").unwrap();
    to_implementing(&store, id, "a1");
    let (status, body) = act(id, json!({ "verb": "takeover" }), None);
    assert_eq!(status, 200);
    assert_eq!(body["recorded"], true);
    assert_eq!(body["dedup_key"], format!("takeover:{id}"));
    let (status, _) = act(id, json!({ "verb": "resume" }), None);
    assert_eq!(status, 200);
    let log = store.replay(id).unwrap();
    assert!(log
        .iter()
        .any(|r| matches!(r.event, TaskEvent::HumanTakeover)
            && r.dedup_key == format!("takeover:{id}")));
    assert!(log.iter().any(
        |r| matches!(r.event, TaskEvent::AgentResume) && r.dedup_key == format!("resume:{id}")
    ));

    // cancel on a Merged task → 409 + zero new events.
    let merged = store.create_task("done", "webrepo").unwrap();
    to_merged(&store, merged, "a2");
    let before = store.replay(merged).unwrap().len();
    let (status, _) = act(merged, json!({ "verb": "cancel" }), None);
    assert_eq!(status, 409);
    assert_eq!(store.replay(merged).unwrap().len(), before);
    // cancel on a non-terminal task → CancelRequested, task-pinned key.
    let cancellable = store.create_task("cancel me", "webrepo").unwrap();
    let (status, body) = act(cancellable, json!({ "verb": "cancel" }), None);
    assert_eq!(status, 200);
    assert_eq!(body["dedup_key"], format!("cancel:{cancellable}"));
    assert_eq!(
        store.project(cancellable).unwrap().state,
        factory_core::state::TaskState::Cancelled
    );

    // approve with no pending plan → the "nothing pending" shape.
    let (status, body) = act(id, json!({ "verb": "approve" }), None);
    assert_eq!(status, 200);
    assert_eq!(body["approved"], false);
    assert_eq!(body["message"], "nothing pending");
    // approve with a pending plan binds it; the actor rides the header.
    let p = store.create_task("plan pending", "webrepo").unwrap();
    store
        .insert_plan_version(p, "hashp", "body", RiskTier::Tier2, &[], &[], &[])
        .unwrap();
    record_all(
        &store,
        p,
        "a3",
        &[
            TaskEvent::PlanningStarted {
                run_id: "pp".into(),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: "hashp".into(),
                tier: RiskTier::Tier2,
            },
        ],
    );
    let (status, body) = act(
        p,
        json!({ "verb": "approve" }),
        Some(("x-forwarded-user", "alice")),
    );
    assert_eq!(status, 200);
    assert_eq!(body["approved"], true);
    assert!(store.approved_plan_version(p).unwrap().is_some());

    // answer on an AwaitingAnswer task: the CLI's exact sequence, actor from
    // the header.
    let q = store.create_task("question", "webrepo").unwrap();
    to_implementing(&store, q, "a4");
    store
        .record(
            q,
            &TaskEvent::AskPending {
                run_id: "aq".into(),
            },
            "a4-ask",
        )
        .unwrap();
    let (status, _) = act(
        q,
        json!({ "verb": "answer", "text": "yes, proceed" }),
        Some(("x-forwarded-user", "bob")),
    );
    assert_eq!(status, 200);
    let log = store.replay(q).unwrap();
    let answered = log
        .iter()
        .find(|r| matches!(r.event, TaskEvent::Answered { .. }))
        .expect("Answered event");
    assert!(answered.dedup_key.starts_with(&format!("answer:{q}:")));
    assert_eq!(
        serde_json::to_value(&answered.event).unwrap()["actor"],
        "bob"
    );
    assert_eq!(store.task_answers(q).unwrap()[0].1, "yes, proceed");
    // answer with no header → the `web` actor.
    let q2 = store.create_task("question two", "webrepo").unwrap();
    to_implementing(&store, q2, "a5");
    store
        .record(
            q2,
            &TaskEvent::AskPending {
                run_id: "aq2".into(),
            },
            "a5-ask",
        )
        .unwrap();
    let (status, _) = act(q2, json!({ "verb": "answer", "text": "ok" }), None);
    assert_eq!(status, 200);
    let log = store.replay(q2).unwrap();
    let answered = log
        .iter()
        .find(|r| matches!(r.event, TaskEvent::Answered { .. }))
        .expect("Answered event");
    assert_eq!(
        serde_json::to_value(&answered.event).unwrap()["actor"],
        "web"
    );

    // escalate_resume on an Escalated task: the rfc3339-suffixed key.
    let e = store.create_task("escalated", "webrepo").unwrap();
    to_implementing(&store, e, "a6");
    store
        .record(
            e,
            &TaskEvent::Escalated {
                reason: EscalationReason::LoopCap,
            },
            "a6-esc",
        )
        .unwrap();
    // Regression: every verb offered for an Escalated task is actionable
    // through THIS endpoint — the TUI names "resume"/"abandon"
    // (reconciliation_verbs) must not ride alongside
    // escalate_resume/escalate_abandon: a bare "resume" sends AgentResume,
    // which the matrix refuses from Escalated, and "abandon" is not a web
    // verb at all.
    let (_, det_e) = get(port, &format!("/api/tasks/{e}"));
    let verbs_e: Vec<String> = det_e["verbs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(verbs_e.contains(&"escalate_resume".to_string()));
    assert!(verbs_e.contains(&"escalate_abandon".to_string()));
    assert!(
        !verbs_e.contains(&"resume".to_string()) && !verbs_e.contains(&"abandon".to_string()),
        "no TUI-named verbs the endpoint cannot act on: {verbs_e:?}"
    );
    let (status, _) = act(e, json!({ "verb": "escalate_resume" }), None);
    assert_eq!(status, 200);
    let log = store.replay(e).unwrap();
    let resumed = log
        .iter()
        .rev()
        .find(|r| matches!(r.event, TaskEvent::EscalationResume))
        .expect("EscalationResume");
    assert!(resumed.dedup_key.starts_with(&format!("escalate:{e}:")));

    // ack_security: acks the pending escalations (no park → no resume).
    let s = store.create_task("security", "webrepo").unwrap();
    to_implementing(&store, s, "a7");
    store
        .raise_security_escalation(s, "sha-s", "secret_leak", None)
        .unwrap();
    let (status, body) = act(s, json!({ "verb": "ack_security" }), None);
    assert_eq!(status, 200);
    assert_eq!(body["acked"], 1);
    assert_eq!(body["resumed"], false);
    assert_eq!(store.pending_security_escalations(s).unwrap(), 0);

    // ack_security on an Escalated task resumes it with the m3: dedup key.
    let s2 = store.create_task("security escalated", "webrepo").unwrap();
    to_implementing(&store, s2, "a8");
    store
        .raise_security_escalation(s2, "sha-s2", "secret_leak", None)
        .unwrap();
    store
        .record(
            s2,
            &TaskEvent::Escalated {
                reason: EscalationReason::SecurityFinding,
            },
            "a8-esc",
        )
        .unwrap();
    let (status, body) = act(s2, json!({ "verb": "ack_security" }), None);
    assert_eq!(status, 200);
    assert_eq!(body["acked"], 1);
    assert_eq!(body["resumed"], true);
    let log = store.replay(s2).unwrap();
    assert!(log
        .iter()
        .any(|r| r.dedup_key.starts_with(&format!("m3:resume:{s2}:"))));

    // finding_override: the false-positive reclassification.
    let f = store.create_task("findings", "webrepo").unwrap();
    to_implementing(&store, f, "a9");
    let finding = Finding {
        reviewer: "correctness".into(),
        head_sha: "sha-f".into(),
        file: "src/x.rs".into(),
        line: 1,
        severity: Severity::Blocking,
        class: FindingClass::BlockingDefect,
        rationale: "r".into(),
        suggested_fix: None,
    };
    assert!(store.insert_finding(f, "rf", &finding).unwrap());
    let (fid, _, _) = store.findings_all(f).unwrap().remove(0);
    let (status, body) = act(
        f,
        json!({ "verb": "finding_override", "finding_id": fid }),
        None,
    );
    assert_eq!(status, 200);
    assert_eq!(body["reclassified"], true);
    let (_, _, f2) = store.findings_all(f).unwrap().remove(0);
    assert_eq!(f2.class, FindingClass::FalsePositive);

    // unknown verb → 400.
    let (status, _) = act(id, json!({ "verb": "nuke" }), None);
    assert_eq!(status, 400);
}

/// AC1 (settings side): an invalid PUT writes NOTHING; a valid PUT rides
/// validate→audit; GET shows effective vs pending distinctly; rollback
/// restores the seed revision.
#[test]
fn settings_endpoints_validate_and_show_effective_vs_pending() {
    let fx = Fixture::new("settings");
    let store = fx.store();
    let mut prompts = BTreeMap::new();
    prompts.insert("planner".to_string(), "seed planner".to_string());
    settings::seed_if_empty(&store, REGISTRY, &prompts).unwrap();

    let st = web_state(store.clone(), &fx);
    let port = spawn(st);

    // Invalid PUT → 400 + zero rows written.
    let before = settings::audit_history(&store, 1000).unwrap().len();
    let (status, body) = put(
        port,
        "/api/settings/global/max_parallel_tasks",
        json!({ "value": "many" }),
        None,
    );
    assert_eq!(status, 400);
    assert!(body["error"].as_str().unwrap().contains("u64"));
    assert!(settings::pending_rows(&store).unwrap().is_empty());
    assert_eq!(settings::audit_history(&store, 1000).unwrap().len(), before);

    // Secret-shaped env + FACTORY_DB → 400.
    let (status, _) = put(
        port,
        "/api/settings/env/GITHUB_TOKEN",
        json!({ "value": "x" }),
        None,
    );
    assert_eq!(status, 400);
    let (status, _) = put(
        port,
        "/api/settings/env/FACTORY_DB",
        json!({ "value": "/elsewhere" }),
        None,
    );
    assert_eq!(status, 400);

    // Valid PUT → 200 + audit row; GET shows pending ≠ effective (the seed
    // baseline, no boot snapshot yet).
    let (status, _) = put(
        port,
        "/api/settings/global/max_parallel_tasks",
        json!({ "value": "7" }),
        Some(("x-forwarded-user", "carol")),
    );
    assert_eq!(status, 200);
    let (status, view) = get(port, "/api/settings");
    assert_eq!(status, 200);
    assert_eq!(view["pending"].as_array().unwrap().len(), 1);
    assert_eq!(view["drift"].as_array().unwrap().len(), 1);
    assert_eq!(view["drift"][0]["effective"], "2");
    assert_eq!(view["drift"][0]["pending"], "7");
    let audit = settings::audit_history(&store, 10).unwrap();
    let row = audit
        .iter()
        .find(|a| a.actor == "carol")
        .expect("audit row");
    assert_eq!(row.old_value.as_deref(), Some("2"));
    assert_eq!(row.new_value.as_deref(), Some("7"));

    // Repo knobs: editable tuning knob OK; policy field and unknown repo
    // rejected.
    let (status, _) = put(
        port,
        "/api/settings/repo/webrepo.drift_warn_threshold",
        json!({ "value": "0.9" }),
        None,
    );
    assert_eq!(status, 200);
    let (status, _) = put(
        port,
        "/api/settings/repo/webrepo.protected_paths",
        json!({ "value": "x" }),
        None,
    );
    assert_eq!(status, 400);
    let (status, _) = put(
        port,
        "/api/settings/repo/ghost.outcome_watch_days",
        json!({ "value": "7" }),
        None,
    );
    assert_eq!(status, 400);

    // Prompts: seeded keys only, non-empty text.
    let (status, _) = put(
        port,
        "/api/settings/prompt/planner",
        json!({ "value": "new planner text" }),
        None,
    );
    assert_eq!(status, 200);
    let (status, _) = put(
        port,
        "/api/settings/prompt/nonexistent",
        json!({ "value": "x" }),
        None,
    );
    assert_eq!(status, 400);

    // Rollback to the seed revision: the pending value returns to the baked
    // one (pending-restart semantics).
    let (status, _) = post(
        port,
        "/api/settings/global/max_parallel_tasks/rollback",
        json!({ "to": "seed" }),
        None,
    );
    assert_eq!(status, 200);
    let pending = settings::pending_rows(&store).unwrap();
    assert_eq!(
        pending
            .iter()
            .find(|p| p.key == "max_parallel_tasks")
            .expect("pending row")
            .value,
        "2"
    );
}

/// Hardening smoke: malformed / chunked / oversized requests are refused,
/// and the server stays up for the next request.
#[test]
fn hardening_rejects_malformed_and_stays_up() {
    let fx = Fixture::new("harden");
    let store = fx.store();
    let st = web_state(store.clone(), &fx);
    let port = spawn(st);

    // Malformed request line.
    let (status, _) = http(port, "GARBAGE\r\n\r\n");
    assert_eq!(status, 400);
    // Chunked body: refused outright.
    let (status, _) = http(
        port,
        "POST /api/tasks/1/actions HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    );
    assert_eq!(status, 400);
    // Oversized body: refused before reading it.
    let (status, _) = http(
        port,
        "POST /api/settings/global/max_parallel_tasks HTTP/1.1\r\nHost: x\r\nContent-Length: 99999999\r\n\r\n",
    );
    assert_eq!(status, 413);
    // The server is still up.
    let (status, _) = get(port, "/api/health");
    assert_eq!(status, 200);
    // The static page renders.
    let (status, _) = http(port, "GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    assert_eq!(status, 200);
    // Unknown route → 404.
    let (status, _) = get(port, "/api/nope");
    assert_eq!(status, 404);
}

/// The registry parse the fixture relies on (guards the fixture itself).
#[test]
fn fixture_registry_parses() {
    assert!(parse_registry(REGISTRY).is_ok());
}
