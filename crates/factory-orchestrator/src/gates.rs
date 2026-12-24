//! The P2 evidence gates (modulation plan §3): mechanical, orchestrator-side
//! verdict checks ported from pi-modulator's completion/review gates into
//! the factory's doctrine — enforcement lives here (orchestrator + state
//! machine), never in the agent.
//!
//! The gates read the RUN TRACE and the DIFF, never the verdict's
//! self-report: an agent-written string is gameable (BenchJack arXiv
//! 2605.12673; Cursor's 2026 audit — 63% of Opus 4.8's SWE-bench Pro
//! "resolutions" retrieved the fix rather than derived it; DebugML), so
//! `checks_run` claims are cross-checked against the commands actually
//! executed in the trace, and the bar is diff-covering new/updated tests,
//! not the repo suite alone (48/51 Workhorses guidance-fixed bugs already
//! passed the repo's existing suite — §9.5). Refusal messages cite the
//! specific missing locus (the pi-modulator `{{missing_…}}` pattern:
//! models cannot find their own errors, only correct them when told where
//! — Huang et al. ICLR 2024; Chen & Shu 2024; Tyen et al. 2024), and the
//! refusal budget is ONE per role (pi-modulator's
//! `shared_completion_refusals: 1`): a second gate-failing verdict binds
//! and the existing machinery (fix batches, `MAX_REVIEW_ROUNDS`, plan
//! cycles) decides — except the implementer, whose spent budget parks
//! `Escalated { VerdictGate }` (the budget-gate precedent, 12A §10).
//!
//! Policy rides `[repos.modulation]` (dark by default): `enabled` gates
//! evaluation, `shadow` records the firing (`VerdictGateRefused` with
//! `refused: false`) without refusing — the P1 shadow doctrine (measure
//! before launching) applied to enforcement.
//!
//! Everything here is pure (verdict + trace text + diff → decision), so
//! the gates are testable without docker, from captured streams — the
//! same discipline as the rest of the crate's decision cores.

use factory_agent::{extract_tool_calls, ImplementerVerdict, EXEC_TOOLS};
use factory_core::event::{Recorded, TaskEvent};
use factory_core::repo::RepoConfig;

use crate::flow::tail_str;

/// The gate name carried by `VerdictGateRefused.gate` — stable wire
/// strings the P3 harvest groups on.
pub const GATE_IMPLEMENTER: &str = "implementer_evidence";
pub const GATE_REVIEWER: &str = "reviewer_evidence";
pub const GATE_PLAN: &str = "plan_matrix";

/// The reviewer verdict-contract rules the round constraint block carries
/// (appended to every reviewer prompt — the same orchestrator-owned
/// constraint region as the frozen-SHA echo rule). Teaches the contract
/// the gates enforce; the enforcement itself is policy-gated.
pub const REVIEWER_GATE_RULES: &str = "\n## Verdict evidence gates (orchestrator-enforced)\n\n\
- A `changes` verdict asserting a `blocking_defect` is cross-checked against your run trace: a runtime/semantic defect claim with no executed command (no build/test/repro run) is refused once and the round re-runs. Static reads do not verify runtime behavior — run something.\n\
- Findings citing only test/evidence files while the diff touches production code are refused: trace the production path from the test flaw, or cite the production defect site.\n\
- Severity and class must agree on blocking-ness: `blocking`/`security` severity requires class `blocking_defect`; a `changes` verdict must carry at least one finding that blocks the round; an `approve` verdict carries none. A blocking→limitation demotion is refused once — it is exactly how `blocking == 0` gets faked past the state machine.\n\
- A refusal cites the specific missing locus; the re-run sees the refusal message. Fix exactly what it names.\n";

/// The gate policy for one repo, derived from `[repos.modulation]`.
/// Dark (no table, or `enabled = false`) = the gates never evaluate:
/// byte-identical behavior to the pre-P2 pipeline. `shadow = true` (the
/// default) = the gates evaluate and the firing is recorded
/// (`refused: false`), but the verdict still binds — measurement before
/// enforcement. `shadow = false` = the owner's deliberate flip: refusals
/// bind (the verdict does not; the round/plan re-runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatePolicy {
    pub enabled: bool,
    pub shadow: bool,
}

impl GatePolicy {
    /// The dark policy: the gates never evaluate (no table, or
    /// `enabled = false`). The spot-audit pass rides it — its rows are
    /// advisory under a terminal sha no readiness predicate reads.
    pub fn dark() -> GatePolicy {
        GatePolicy {
            enabled: false,
            shadow: true,
        }
    }

    pub fn of(cfg: &RepoConfig) -> GatePolicy {
        match &cfg.modulation {
            Some(m) if m.enabled => GatePolicy {
                enabled: true,
                shadow: m.shadow,
            },
            _ => GatePolicy {
                enabled: false,
                shadow: true,
            },
        }
    }

    /// Live = enabled and not shadow: refusals bind.
    pub fn live(&self) -> bool {
        self.enabled && !self.shadow
    }
}

/// One fired gate: the gate's name (the event's `gate` field) and the
/// refusal message — the specific missing loci, one per line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateRefusal {
    pub gate: &'static str,
    pub reason: String,
}

/// What the wiring does with a fired gate, given the policy and the
/// per-role refusal budget state. `refused = false` means "record the
/// firing, the verdict/plan binds": shadow mode, or the budget is spent.
/// The caller's consequences differ per gate (the implementer parks
/// `Escalated` on a spent budget; the reviewer and planner let the
/// existing machinery decide) — this function only decides refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateDecision {
    pub refused: bool,
}

pub fn gate_decision(policy: &GatePolicy, budget_spent: bool) -> GateDecision {
    GateDecision {
        refused: policy.enabled && !policy.shadow && !budget_spent,
    }
}

/// Whether this role's one-refusal budget is spent: any
/// `VerdictGateRefused` recorded for a run whose id starts with
/// `run_prefix` (the `factory-task<id>-<role>-` convention). Scoped per
/// (task, role) — deliberately coarser than per-round: the gate nudges a
/// role once per task, and the sha-level refinement is P4's A/B question,
/// not a guess baked in here.
pub fn refusal_budget_spent(replay: &[Recorded], run_prefix: &str) -> bool {
    replay.iter().any(|r| {
        matches!(
            &r.event,
            TaskEvent::VerdictGateRefused { run_id, .. } if run_id.starts_with(run_prefix)
        )
    })
}

/// The most recent refusal for `run_prefix` that nothing has superseded
/// yet — the note the re-dispatch prompt carries. `superseded` decides
/// staleness: a `PlanGenerated` after a plan refusal, or a
/// `FindingsConsolidated` after a reviewer refusal, closes the loop the
/// refusal was about (the refusal is history, never re-injected).
pub fn latest_unanswered_refusal(
    replay: &[Recorded],
    run_prefix: &str,
    superseded: impl Fn(&TaskEvent) -> bool,
) -> Option<String> {
    let idx = replay.iter().rposition(|r| {
        matches!(
            &r.event,
            TaskEvent::VerdictGateRefused { run_id, .. } if run_id.starts_with(run_prefix)
        )
    })?;
    let stale = replay[idx + 1..].iter().any(|r| superseded(&r.event));
    if stale {
        return None;
    }
    match &replay[idx].event {
        TaskEvent::VerdictGateRefused { reason, .. } => Some(reason.clone()),
        _ => None,
    }
}

// ---------------------------------------------------------------- shared

/// Whitespace-tokenize a command (the matching unit: a claim or gate is
/// "executed" when its tokens are a subset of an executed command's —
/// the agent ran at least what it claimed / what the registry demands,
/// possibly with extra arguments or chained commands).
fn tokens(cmd: &str) -> Vec<&str> {
    cmd.split_whitespace().collect()
}

fn tokens_subset(a: &[&str], b: &[&str]) -> bool {
    !a.is_empty() && a.iter().all(|t| b.contains(t))
}

/// The diff's added lines (a `+` line that is not a `+++` header),
/// stripped of the marker — the test-marker scan reads these.
fn diff_added_lines(diff: &str) -> Vec<&str> {
    diff.lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .map(|l| &l[1..])
        .collect()
}

/// Test/evidence file heuristic (the factory's shapes, no regex):
/// `tests/`/`test/`/`spec(s)/` directory segments, `test_*` basenames,
/// `*_test.{rs,go,py}`, `*.test.*`/`*.spec.*`, and the factory's own
/// record/evidence docs under `docs/factory/`.
pub fn is_test_or_evidence_path(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    let segs: Vec<&str> = p.split('/').collect();
    let dirs = &segs[..segs.len().saturating_sub(1)];
    if dirs
        .iter()
        .any(|s| matches!(*s, "tests" | "test" | "spec" | "specs"))
    {
        return true;
    }
    let base = segs.last().copied().unwrap_or("");
    base.starts_with("test_")
        || base.ends_with("_test.rs")
        || base.ends_with("_test.go")
        || base.ends_with("_test.py")
        || base.contains(".test.")
        || base.contains(".spec.")
        || p.starts_with("docs/factory/")
}

/// Test code markers in added diff lines — the Rust reality: unit tests
/// live in production files as `#[cfg(test)] mod tests`, so a path-only
/// check would refuse every Rust task that tests inline. A marker hit is
/// the diff-covering-test evidence when no test FILE is touched.
const TEST_MARKERS: &[&str] = &[
    "#[test]",      // Rust unit test
    "#[cfg(test)]", // Rust test module
    "def test_",    // Python
    "fn test_",     // Rust helper
    "func Test",    // Go
    "test(",        // JS/TS runners
    "it(",          // mocha/rspec style
    "describe(",    // jest/mocha
];

// ---------------------------------------------------------------- implementer

/// The implementer evidence gate (P2 deliverable 1): a `done` verdict is
/// refused when —
///
/// 1. a `checks_run` claim is not backed by a command executed in the
///    trace (the self-report is never trusted — §9.5's gameability fix);
/// 2. the repo's declared gate commands were never executed (the agent
///    verified nothing against the repo's bar); or
/// 3. the diff adds/updates no test (path heuristic OR test-code marker
///    in added lines — the diff-covering bar, because the repo suite
///    alone already passed 48/51 guidance-fixed bugs).
///
/// Every failing condition lands in ONE message (the budget is one
/// refusal — the re-dispatch must see the whole picture), each line
/// citing its locus. `blocked` verdicts never gate (the human re-plans
/// those; there is no done-claim to verify).
pub fn implementer_evidence_gate(
    checks: &[String],
    verdict: &ImplementerVerdict,
    trace: &str,
    touched: &[String],
    diff: &str,
) -> Result<(), GateRefusal> {
    if verdict.status != "done" {
        return Ok(());
    }
    let calls = extract_tool_calls(trace);
    let executed: Vec<String> = calls
        .iter()
        .filter(|c| EXEC_TOOLS.contains(&c.name.as_str()))
        .filter_map(|c| c.command.clone())
        .collect();
    let mut lines: Vec<String> = Vec::new();

    // 1. Claims must be trace-backed.
    if let Some(claims) = &verdict.checks_run {
        for claim in claims {
            let ct = tokens(claim);
            if ct.is_empty() {
                continue;
            }
            let backed = executed.iter().any(|e| tokens_subset(&ct, &tokens(e)));
            if !backed {
                lines.push(format!(
                    "unbacked claim: `checks_run` lists `{}` but no command executed in the \
                     trace contains it — the gate reads the trace, never the self-report; run \
                     the command (or drop the claim)",
                    claim
                ));
            }
        }
    }

    // 2. The repo's gate commands must have actually run.
    if !checks.is_empty() {
        let any_gate_run = checks.iter().any(|gate| {
            let gt = tokens(gate);
            !gt.is_empty() && executed.iter().any(|e| tokens_subset(&gt, &tokens(e)))
        });
        if !any_gate_run {
            let gates = checks
                .iter()
                .map(|c| format!("`{c}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let seen = if executed.is_empty() {
                "(no commands executed at all)".to_string()
            } else {
                executed
                    .iter()
                    .map(|c| format!("`{}`", tail_str(c, 80)))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            lines.push(format!(
                "repo gates not executed: the registry declares {gates} but no executed command \
                 contains any of them — run the repo's verification; the trace shows: {seen}"
            ));
        }
    }

    // 3. The diff must add/update a test covering the change.
    let has_test_path = touched.iter().any(|p| is_test_or_evidence_path(p));
    let has_test_marker = diff_added_lines(diff)
        .iter()
        .any(|l| TEST_MARKERS.iter().any(|m| l.contains(m)));
    if !has_test_path && !has_test_marker {
        let locus = if touched.is_empty() {
            "nothing (no committed changes — commit the work before the verdict)".to_string()
        } else {
            format!("{} path(s), none of them tests", touched.len())
        };
        lines.push(format!(
            "no test covering the diff: the change touches {locus} with no test file \
             added/updated and no test code in the diff — the repo suite alone is the wrong bar \
             (guidance-fixed bugs routinely already pass it); add a test that covers the diff"
        ));
    }

    if lines.is_empty() {
        Ok(())
    } else {
        Err(GateRefusal {
            gate: GATE_IMPLEMENTER,
            reason: lines.join("\n"),
        })
    }
}

// ---------------------------------------------------------------- reviewer

/// Does one wire finding block the round? The `Finding::blocks` shape on
/// the wire vocabulary (class `blocking_defect` OR severity
/// `blocking`/`security`) — the gate reads the verdict's strings, the
/// consolidation reads the bound enums; same rule, two representations.
fn finding_blocks(f: &factory_agent::FactoryFinding) -> bool {
    f.class == "blocking_defect" || f.severity == "blocking" || f.severity == "security"
}

/// The reviewer verdict gates (P2 deliverable 2), evaluated together so
/// one refusal message carries every missing locus:
///
/// - R1 `changes` + a `blocking_defect` finding + NO executed command in
///   the trace: a runtime/semantic defect claim with no verification
///   evidence is refused (§9.6 prices this detection-dependent gate as an
///   upper bound — self-preference — but the consistency half, claim vs
///   evidence, survives it);
/// - R2 every finding cites test/evidence files while the diff touches
///   production: the "trace prod from test flaw" gate (a test-only diff
///   makes test-file findings legitimate — the diff condition guards it);
/// - R3 blocking-consistency at the `blocking == 0` seam (state.rs): a
///   `changes` verdict whose findings are ALL limitations (the demotion
///   shape), a finding carrying blocking/security severity with a
///   limitation class, or an `approve` carrying blocking/security
///   findings. Detection-independent — these check internal inconsistency,
///   not detection (§9.6).
pub fn reviewer_evidence_gate(
    verdict: &factory_agent::ReviewerVerdict,
    trace: &str,
    touched: &[String],
) -> Result<(), GateRefusal> {
    let mut lines: Vec<String> = Vec::new();
    let executed_something = extract_tool_calls(trace)
        .iter()
        .any(|c| EXEC_TOOLS.contains(&c.name.as_str()));

    // R1: runtime claim without verification evidence.
    if verdict.status == "changes" && !executed_something {
        for f in &verdict.findings {
            if f.class == "blocking_defect" {
                lines.push(format!(
                    "runtime-claim-unverified: `changes` asserts a blocking_defect at \
                     `{}:{}` but the run trace shows no executed command — a runtime/semantic \
                     defect claim needs verification evidence (run a build/test/repro); static \
                     reads do not verify runtime behavior",
                    f.file, f.line
                ));
            }
        }
    }

    // R2: test-only findings against a production diff.
    if !verdict.findings.is_empty() {
        let all_test = verdict
            .findings
            .iter()
            .all(|f| is_test_or_evidence_path(&f.file));
        let prod_in_diff = touched.iter().any(|p| !is_test_or_evidence_path(p));
        if all_test && prod_in_diff {
            let files = verdict
                .findings
                .iter()
                .map(|f| format!("`{}`", f.file))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!(
                "test-only findings: all {} finding(s) cite test/evidence files ({files}) while \
                 the diff touches production code — trace the production path from the test \
                 flaw, or cite the production defect site",
                verdict.findings.len()
            ));
        }
    }

    // R3: blocking-consistency at the blocking == 0 seam.
    let blocking_count = verdict
        .findings
        .iter()
        .filter(|f| finding_blocks(f))
        .count();
    if verdict.status == "changes" && blocking_count == 0 && !verdict.findings.is_empty() {
        lines.push(format!(
            "blocking-demoted: status `changes` but no finding blocks the round (all {} \
             finding(s) are limitations) — a `changes` verdict must carry at least one finding \
             with class `blocking_defect` or severity `blocking`/`security`; this is exactly how \
             `blocking == 0` gets faked past the state machine",
            verdict.findings.len()
        ));
    }
    for f in &verdict.findings {
        let sev_blocking = f.severity == "blocking" || f.severity == "security";
        let limitation_class = matches!(
            f.class.as_str(),
            "non_blocking_suggestion" | "false_positive" | "maintainability"
        );
        if sev_blocking && limitation_class {
            lines.push(format!(
                "blocking-demoted: `{}:{}` carries severity `{}` with limitation class `{}` — \
                 blocking severity requires class `blocking_defect`; pick one and be consistent",
                f.file, f.line, f.severity, f.class
            ));
        }
    }
    if verdict.status == "approve" {
        for f in &verdict.findings {
            if f.severity == "blocking" || f.severity == "security" {
                lines.push(format!(
                    "approve-with-blocking: status `approve` carries a `{}` finding at \
                     `{}:{}` — an approval cannot coexist with a blocking/security finding; \
                     classify the verdict `changes` or resolve the finding",
                    f.severity, f.file, f.line
                ));
            }
        }
    }

    if lines.is_empty() {
        Ok(())
    } else {
        Err(GateRefusal {
            gate: GATE_REVIEWER,
            reason: lines.join("\n"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_agent::{FactoryFinding, ReviewerVerdict};
    use factory_core::event::TaskEvent;

    fn rec(seq: i64, event: TaskEvent) -> Recorded {
        Recorded {
            seq,
            task_id: 1,
            dedup_key: format!("k{seq}"),
            at: chrono::Utc::now(),
            event,
        }
    }

    fn refusal(run_id: &str, gate: &str, refused: bool) -> Recorded {
        rec(
            0,
            TaskEvent::VerdictGateRefused {
                run_id: run_id.into(),
                gate: gate.into(),
                reason: "locus".into(),
                refused,
            },
        )
    }

    fn impl_verdict(status: &str, checks_run: Option<Vec<&str>>) -> ImplementerVerdict {
        ImplementerVerdict {
            status: status.into(),
            summary: Some("built it".into()),
            evidence: Some("green".into()),
            risk: Some("none".into()),
            how_to_revert: Some("revert".into()),
            visuals: None,
            checks_run: checks_run.map(|v| v.into_iter().map(String::from).collect()),
        }
    }

    fn finding(file: &str, line: u32, severity: &str, class: &str) -> FactoryFinding {
        FactoryFinding {
            file: file.into(),
            line,
            severity: severity.into(),
            class: class.into(),
            rationale: "r".into(),
            suggested_fix: None,
        }
    }

    fn reviewer_verdict(status: &str, findings: Vec<FactoryFinding>) -> ReviewerVerdict {
        ReviewerVerdict {
            status: status.into(),
            findings,
            summary: None,
            head_sha: None,
            tier_raise: None,
        }
    }

    fn trace_with(command: &str) -> String {
        format!(
            "{{\"type\":\"tool_execution_start\",\"toolCallId\":\"t1\",\"toolName\":\"bash\",\
             \"args\":{{\"command\":{:?}}}}}\n",
            command
        )
    }

    fn trace_reads_only() -> String {
        "{\"type\":\"tool_execution_start\",\"toolCallId\":\"t1\",\"toolName\":\"read\",\
         \"args\":{\"path\":\"src/main.rs\"}}\n"
            .to_string()
    }

    // -------------------------------------------------- implementer gate

    #[test]
    fn implementer_gate_refuses_unbacked_claims() {
        // The §9.5 gameability fix: a claim the trace does not back is a
        // refusal citing the claim — listing `make test` without running
        // it no longer passes.
        let v = impl_verdict("done", Some(vec!["make test"]));
        let err = implementer_evidence_gate(
            &["make test".to_string()],
            &v,
            &trace_reads_only(),
            &["crates/x/tests/t.rs".to_string()],
            "+#[test] fn t() {}",
        )
        .unwrap_err();
        assert_eq!(err.gate, GATE_IMPLEMENTER);
        assert!(err.reason.contains("make test"), "{}", err.reason);
        assert!(err.reason.contains("unbacked claim"), "{}", err.reason);
    }

    #[test]
    fn implementer_gate_refuses_when_repo_gates_unexecuted() {
        // The agent ran ad-hoc commands but none of the repo's gates:
        // refusal cites the declared gates and what the trace shows.
        let v = impl_verdict("done", None);
        let err = implementer_evidence_gate(
            &[
                "cargo fmt --all -- --check".to_string(),
                "cargo test --workspace --all-targets".to_string(),
            ],
            &v,
            &trace_with("ls -la"),
            &["crates/x/tests/t.rs".to_string()],
            "+#[test] fn t() {}",
        )
        .unwrap_err();
        assert!(
            err.reason.contains("repo gates not executed"),
            "{}",
            err.reason
        );
        assert!(
            err.reason.contains("cargo test --workspace --all-targets"),
            "{}",
            err.reason
        );
    }

    #[test]
    fn implementer_gate_refuses_diff_without_tests() {
        // The §9.5 bar: the repo suite is not enough — the diff itself
        // must add/update a test. Production-only diff => refusal.
        let v = impl_verdict("done", None);
        let err = implementer_evidence_gate(
            &["make test".to_string()],
            &v,
            &trace_with("make test"),
            &["src/main.rs".to_string()],
            "+fn helper() {}",
        )
        .unwrap_err();
        assert!(
            err.reason.contains("no test covering the diff"),
            "{}",
            err.reason
        );
    }

    #[test]
    fn implementer_gate_passes_clean_done_verdict() {
        // Clean: claim backed by an executed command, a repo gate
        // executed, a test file in the diff — the gate is silent and the
        // verdict proceeds untouched.
        let v = impl_verdict("done", Some(vec!["make test"]));
        assert!(implementer_evidence_gate(
            &["make test".to_string()],
            &v,
            &trace_with("make test"),
            &["crates/x/tests/t.rs".to_string()],
            "+fn prod() {}",
        )
        .is_ok());
    }

    #[test]
    fn implementer_gate_accepts_inline_rust_tests() {
        // The Rust reality: unit tests live in production files as
        // `#[cfg(test)] mod tests` — the marker scan is the diff-covering
        // evidence when no test FILE is touched.
        let v = impl_verdict("done", None);
        assert!(implementer_evidence_gate(
            &["make test".to_string()],
            &v,
            &trace_with("make test"),
            &["crates/x/src/lib.rs".to_string()],
            "+#[cfg(test)]\n+mod tests {\n+    #[test]\n+    fn t() {}\n+}",
        )
        .is_ok());
    }

    #[test]
    fn implementer_gate_ignores_blocked_verdicts() {
        // `blocked` is the honest-block path (the human re-plans); there
        // is no done-claim to verify.
        let v = impl_verdict("blocked", None);
        assert!(implementer_evidence_gate(&["make test".to_string()], &v, "", &[], "",).is_ok());
    }

    #[test]
    fn implementer_gate_reports_every_missing_locus_at_once() {
        // One refusal budget => the message must carry the whole picture:
        // unbacked claim AND unexecuted repo gate AND no test.
        let v = impl_verdict("done", Some(vec!["make test", "make lint"]));
        let err = implementer_evidence_gate(
            &["make test".to_string()],
            &v,
            &trace_reads_only(),
            &["src/main.rs".to_string()],
            "+fn helper() {}",
        )
        .unwrap_err();
        assert!(err.reason.contains("unbacked claim"), "{}", err.reason);
        assert!(
            err.reason.contains("repo gates not executed"),
            "{}",
            err.reason
        );
        assert!(err.reason.contains("no test covering"), "{}", err.reason);
    }

    // ----------------------------------------------------- reviewer gate

    #[test]
    fn reviewer_gate_refuses_unverified_runtime_claim() {
        // R1: `changes` + blocking_defect + a trace with only reads =>
        // refusal citing the finding site.
        let v = reviewer_verdict(
            "changes",
            vec![finding("src/main.rs", 42, "blocking", "blocking_defect")],
        );
        let err = reviewer_evidence_gate(&v, &trace_reads_only(), &["src/main.rs".to_string()])
            .unwrap_err();
        assert_eq!(err.gate, GATE_REVIEWER);
        assert!(
            err.reason.contains("runtime-claim-unverified"),
            "{}",
            err.reason
        );
        assert!(err.reason.contains("src/main.rs:42"), "{}", err.reason);
    }

    #[test]
    fn reviewer_gate_passes_verified_runtime_claim() {
        // R1 clean: the same verdict WITH an executed command passes.
        let v = reviewer_verdict(
            "changes",
            vec![finding("src/main.rs", 42, "blocking", "blocking_defect")],
        );
        assert!(reviewer_evidence_gate(
            &v,
            &trace_with("cargo test"),
            &["src/main.rs".to_string()]
        )
        .is_ok());
    }

    #[test]
    fn reviewer_gate_refuses_test_only_findings_against_production_diff() {
        // R2: every finding cites a test file while the diff touches
        // production => refusal naming the cited files.
        let v = reviewer_verdict(
            "changes",
            vec![finding(
                "tests/test_flow.py",
                10,
                "blocking",
                "blocking_defect",
            )],
        );
        let err = reviewer_evidence_gate(
            &v,
            &trace_with("pytest"),
            &["src/main.rs".to_string(), "tests/test_flow.py".to_string()],
        )
        .unwrap_err();
        assert!(err.reason.contains("test-only findings"), "{}", err.reason);
        assert!(err.reason.contains("tests/test_flow.py"), "{}", err.reason);
    }

    #[test]
    fn reviewer_gate_passes_test_only_findings_on_test_only_diff() {
        // R2 guard: a test-only diff makes test-file findings legitimate.
        let v = reviewer_verdict(
            "changes",
            vec![finding(
                "tests/test_flow.py",
                10,
                "blocking",
                "blocking_defect",
            )],
        );
        assert!(reviewer_evidence_gate(
            &v,
            &trace_with("pytest"),
            &["tests/test_flow.py".to_string()]
        )
        .is_ok());
    }

    #[test]
    fn reviewer_gate_refuses_blocking_demotion_shapes() {
        // R3a: `changes` with every finding demoted to a limitation — the
        // exact shape that fakes `blocking == 0` past state.rs.
        let demoted = reviewer_verdict(
            "changes",
            vec![finding(
                "src/main.rs",
                7,
                "minor",
                "non_blocking_suggestion",
            )],
        );
        let err = reviewer_evidence_gate(&demoted, "", &["src/main.rs".to_string()]).unwrap_err();
        assert!(err.reason.contains("blocking-demoted"), "{}", err.reason);

        // R3b: blocking severity with a limitation class.
        let mismatch = reviewer_verdict(
            "changes",
            vec![finding("src/main.rs", 8, "security", "maintainability")],
        );
        let err = reviewer_evidence_gate(
            &mismatch,
            &trace_with("cargo test"),
            &["src/main.rs".into()],
        )
        .unwrap_err();
        assert!(err.reason.contains("blocking-demoted"), "{}", err.reason);

        // R3c: approve while carrying a blocking finding (§9.6 consistency).
        let approve_blocking = reviewer_verdict(
            "approve",
            vec![finding("src/main.rs", 9, "blocking", "blocking_defect")],
        );
        let err =
            reviewer_evidence_gate(&approve_blocking, "", &["src/main.rs".into()]).unwrap_err();
        assert!(
            err.reason.contains("approve-with-blocking"),
            "{}",
            err.reason
        );
    }

    #[test]
    fn reviewer_gate_passes_clean_verdicts() {
        // approve, no findings.
        let clean_approve = reviewer_verdict("approve", vec![]);
        assert!(reviewer_evidence_gate(&clean_approve, "", &["src/main.rs".into()]).is_ok());
        // changes + a verified blocking defect at a production site +
        // consistent severity/class.
        let clean_changes = reviewer_verdict(
            "changes",
            vec![finding("src/main.rs", 42, "blocking", "blocking_defect")],
        );
        assert!(reviewer_evidence_gate(
            &clean_changes,
            &trace_with("cargo test"),
            &["src/main.rs".to_string()]
        )
        .is_ok());
        // escalate is never gated (the human decides; no round binding).
        let escalated = reviewer_verdict(
            "escalate",
            vec![finding("src/auth.rs", 1, "blocking", "blocking_defect")],
        );
        assert!(
            reviewer_evidence_gate(&escalated, &trace_reads_only(), &["src/auth.rs".into()])
                .is_ok()
        );
    }

    // ------------------------------------------------ policy and budget

    #[test]
    fn gate_decision_encodes_shadow_and_budget() {
        let live = GatePolicy {
            enabled: true,
            shadow: false,
        };
        let shadow = GatePolicy {
            enabled: true,
            shadow: true,
        };
        let dark = GatePolicy {
            enabled: false,
            shadow: true,
        };
        // Live + budget available => refuse.
        assert!(gate_decision(&live, false).refused);
        // Shadow => record without refusing (the P1 doctrine applied).
        assert!(!gate_decision(&shadow, false).refused);
        // Budget spent => no second refusal (whatever the mode).
        assert!(!gate_decision(&live, true).refused);
        assert!(!gate_decision(&shadow, true).refused);
        // Dark => never refuses (the gates do not even evaluate).
        assert!(!gate_decision(&dark, false).refused);
    }

    /// A minimal parseable registry entry (the `repo.rs` EXAMPLE shape,
    /// trimmed) — the policy test only needs a `RepoConfig` to hang the
    /// `[repos.modulation]` knob on.
    fn gate_repo() -> RepoConfig {
        factory_core::repo::parse_registry(
            "[[repos]]\nname = \"gates\"\ngithub = { owner = \"o\", repo = \"r\" }\n\
             checkout = \"/repos/r\"\nbase_branch = \"master\"\n\
             runner_image = \"factory-runner-rust:local\"\nchecks = []\n\
             protected_paths = []\nenv_allowlist = []\nworktrees_root = \"/worktrees\"\n\
             required_checks = []\nreviewers = []\nregistries = []\negress_allow = []\n\
             secrets = []\n",
        )
        .expect("fixture registry parses")
        .remove(0)
    }

    #[test]
    fn policy_derives_from_the_modulation_knob() {
        let mut cfg = gate_repo();
        cfg.modulation = None;
        assert!(!GatePolicy::of(&cfg).enabled);
        cfg.modulation = Some(factory_core::repo::ModulationCfg {
            enabled: false,
            shadow: false,
            profile_dir: "modulation".into(),
        });
        assert!(!GatePolicy::of(&cfg).enabled, "enabled=false is dark");
        cfg.modulation = Some(factory_core::repo::ModulationCfg {
            enabled: true,
            shadow: true,
            profile_dir: "modulation".into(),
        });
        let p = GatePolicy::of(&cfg);
        assert!(p.enabled && p.shadow && !p.live());
        cfg.modulation = Some(factory_core::repo::ModulationCfg {
            enabled: true,
            shadow: false,
            profile_dir: "modulation".into(),
        });
        assert!(GatePolicy::of(&cfg).live());
    }

    #[test]
    fn refusal_budget_is_one_per_role_prefix() {
        let replay = vec![
            rec(1, TaskEvent::ImplementationStarted { run_id: "a".into() }),
            refusal("factory-task1-correctness-1", GATE_REVIEWER, true),
        ];
        assert!(refusal_budget_spent(&replay, "factory-task1-correctness-"));
        assert!(!refusal_budget_spent(&replay, "factory-task1-security-"));
        assert!(!refusal_budget_spent(
            &replay[..1],
            "factory-task1-correctness-"
        ));
    }

    #[test]
    fn latest_unanswered_refusal_goes_stale_when_superseded() {
        let mut refusal = refusal("factory-task1-correctness-2", GATE_REVIEWER, true);
        refusal.seq = 5;
        let replay = vec![
            rec(1, TaskEvent::ImplementationStarted { run_id: "a".into() }),
            refusal,
        ];
        let superseded_by_consolidation =
            |e: &TaskEvent| matches!(e, TaskEvent::FindingsConsolidated { .. });
        // Nothing after it => the note rides the re-dispatch.
        assert_eq!(
            latest_unanswered_refusal(
                &replay,
                "factory-task1-correctness-",
                superseded_by_consolidation
            )
            .as_deref(),
            Some("locus")
        );
        // A consolidation after it closes the round => stale.
        let mut replay2 = replay.clone();
        replay2.push(rec(
            9,
            TaskEvent::FindingsConsolidated {
                head_sha: "sha".into(),
                blocking: 0,
            },
        ));
        assert!(latest_unanswered_refusal(
            &replay2,
            "factory-task1-correctness-",
            superseded_by_consolidation
        )
        .is_none());
        // A different role's refusal is not this role's note.
        assert!(latest_unanswered_refusal(
            &replay,
            "factory-task1-security-",
            superseded_by_consolidation
        )
        .is_none());
    }

    #[test]
    fn test_path_heuristic_covers_the_factory_shapes() {
        for t in [
            "crates/x/tests/t.rs",
            "tests/test_flow.py",
            "test_flow.py",
            "src/foo_test.rs",
            "main_test.go",
            "src/app.test.ts",
            "src/app.spec.ts",
            "docs/factory/task-3/evidence.md",
        ] {
            assert!(is_test_or_evidence_path(t), "{t} is test/evidence");
        }
        for p in [
            "src/main.rs",
            "crates/factory-core/src/state.rs",
            "docs/readme.md",
            "latest.rs",
        ] {
            assert!(!is_test_or_evidence_path(p), "{p} is production");
        }
    }
}
