//! The trust ladder — INERT (`docs/specs/15A-trust-ladder.md`).
//!
//! Pure, IO-free, async-free predicates encoding the 15A design: class
//! validity, graduation gates, revocation triggers, authority reset.
//! Inert means inert: nothing outside this module and its tests references
//! any symbol here; no `TaskEvent`/`TaskState` variant exists for trust (the
//! event enum is S5 identity — activation is a future decision, 15A §8.5);
//! no `config/repos.toml` key exists; no CLI surface exists. The module is
//! the falsification harness in code: the gap report's critique that
//! criteria→evidence binding is LLM-judged prose is the reason these rules
//! ship testable from day one — activation later becomes wiring, not
//! redesign.
//!
//! Every threshold here is a spec first-value — a tuning target for the
//! quarterly regulator review (`docs/ops-quarterly.md`), not a frozen
//! constant. The `now` parameter on every predicate keeps them total and
//! deterministic: no clock reads in production code, so tests pin exact
//! window boundaries (89 vs 90 days, 19 vs 20 tasks).

use chrono::{DateTime, Utc};

use crate::plan::scope_drift;
use crate::tier::RiskTier;

// ── rungs and authority ──────────────────────────────────────────────────

/// Authority rungs (15A §2). `L2` is strictly downstream of `L1`: merge
/// execution is never granted without earned plan approval. There is no
/// `L3` — the always-human list (15A §7) is closed and rule-based.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rung {
    /// Human approves the plan, human merges — the default, today, forever
    /// unless earned.
    L0,
    /// Earned plan auto-approval for the class; human still merges.
    L1,
    /// Earned auto-approval + factory merge execution — requires rung A
    /// evidence AND a human branch-protection act AND the operator's
    /// written acceptance of detection-without-response (15A §5).
    L2,
}

/// A class's standing authority (15A §2). The two dials are earned
/// separately; `merge` never stands above `approval`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrustAuthority {
    pub approval: Rung,
    pub merge: Rung,
}

impl TrustAuthority {
    /// The authority a rung stands at: approval and merge together (L2
    /// ⇒ both dials L2 — merge never without approval, 15A §2).
    pub fn for_rung(target: Rung) -> Self {
        TrustAuthority {
            approval: target,
            merge: target,
        }
    }

    /// True when the class holds authority above the default. Revocation
    /// (15A §6) is only meaningful for standing authority: a class at
    /// L0/L0 has nothing to lose, task-level anomalies park to the human
    /// regardless (15A §8.1).
    pub fn is_standing(&self) -> bool {
        self.approval > Rung::L0 || self.merge > Rung::L0
    }
}

/// 15A §6 row R8 — **rules changed**: any edit to the class table,
/// `protected_paths`, tier rules, or thresholds drops ALL classes to L0,
/// regardless of how high each stood (evidence predates the rules). Not
/// evidence-based and cannot be: this is the reset itself. Re-graduation
/// after any revocation requires a fresh full evidence window — no
/// snap-back. Test: `rules_change_resets_all_authority`.
pub fn reset_after_rules_change() -> TrustAuthority {
    TrustAuthority {
        approval: Rung::L0,
        merge: Rung::L0,
    }
}

// ── task classes ─────────────────────────────────────────────────────────

/// A registry-declared narrow task shape (15A §3). The class table is
/// registry data = S5 policy = protected path: editing it is a human
/// commit. Membership is a function of the change's shape, nothing about
/// who or what wrote it (C-H4: "set by the change, not the author").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustClass {
    pub name: String,
    /// Scope-shape globs, same segment-glob semantics as `scope_paths` /
    /// `protected_paths` (`crate::plan::scope_drift`) — restricted to the
    /// decidable shapes below.
    pub globs: Vec<String>,
    pub max_files: u64,
    pub max_lines: u64,
    /// The declared tier gate. Validity requires `Tier1` (15A §3): the
    /// gap this design closes is explicitly about Tier-1 work.
    pub tier: RiskTier,
}

/// Why a class is a load failure (15A §3): strict-parse culture — an
/// invalid class is a load failure, never a silently ignored knob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassInvalid {
    EmptyName,
    EmptyGlobs,
    NotTier1(RiskTier),
    /// A class glob and a protected glob overlap — a class may never
    /// include a protected path.
    ProtectedOverlap {
        glob: String,
        protected: String,
    },
    /// A glob shape whose disjointness from `protected_paths` cannot be
    /// proven with the existing matcher — fail closed, never an accepted
    /// knob.
    GlobShape(String),
}

/// 15A §3 validity, decided with `plan::scope_drift`'s matching semantics
/// in both directions — no new predicate language. A class glob must be an
/// exact path (no `*`) or a `<prefix>/**` prefix form (non-empty prefix,
/// itself wildcard-free): the two shapes `protected_paths` actually takes
/// in every registry entry. Over those shapes, overlap is complete: one
/// glob covers the other iff `scope_drift` of the pair comes back empty
/// (the covered side is the "touched" argument). Over general shapes the
/// oracle is not complete (`**/*.rs` vs `src/**` overlap without either
/// covering the other), so such shapes are a load failure.
///
/// Tests: `class_intersecting_protected_paths_is_invalid`,
/// `tier_two_or_above_class_is_invalid`, `unprovable_glob_shape_is_invalid`.
pub fn class_validity(class: &TrustClass, protected_paths: &[String]) -> Result<(), ClassInvalid> {
    if class.name.is_empty() {
        return Err(ClassInvalid::EmptyName);
    }
    if class.globs.is_empty() {
        return Err(ClassInvalid::EmptyGlobs);
    }
    if class.tier != RiskTier::Tier1 {
        return Err(ClassInvalid::NotTier1(class.tier));
    }
    for glob in &class.globs {
        check_glob_shape(glob, &class.name)?;
        for protected in protected_paths {
            let covered_by_protected =
                scope_drift(std::slice::from_ref(protected), std::slice::from_ref(glob)).is_empty();
            let covers_protected =
                scope_drift(std::slice::from_ref(glob), std::slice::from_ref(protected)).is_empty();
            if covered_by_protected || covers_protected {
                return Err(ClassInvalid::ProtectedOverlap {
                    glob: glob.clone(),
                    protected: protected.clone(),
                });
            }
        }
    }
    Ok(())
}

fn check_glob_shape(glob: &str, class_name: &str) -> Result<(), ClassInvalid> {
    let unprovable = |why: &str| {
        ClassInvalid::GlobShape(format!(
            "class '{class_name}': glob {glob:?} — {why}; use an exact path or <prefix>/**"
        ))
    };
    if glob.is_empty() {
        return Err(unprovable("empty glob"));
    }
    if let Some(prefix) = glob.strip_suffix("/**") {
        if prefix.is_empty() || prefix.contains('*') {
            return Err(unprovable("wildcards in the prefix"));
        }
        return Ok(());
    }
    if glob.contains('*') {
        return Err(unprovable("wildcards outside a trailing /**"));
    }
    Ok(())
}

/// A change is within the class's declared shape limits (15A §3).
pub fn within_shape_limits(class: &TrustClass, files: u64, lines: u64) -> bool {
    files <= class.max_files && lines <= class.max_lines
}

/// A task is a class member iff every touched path is inside the class
/// globs and the change is within the shape limits — the same
/// `plan::scope_drift` machinery with the class globs as the scope,
/// evaluated at plan-approval time against the plan's declared
/// `scope_paths`, and post-hoc against `git diff --name-only base...head`
/// (15A §3). An empty touched set is not membership: a vacuous match would
/// make every empty-scope plan a member. Test:
/// `class_membership_and_shape_limits`.
pub fn class_membership(class: &TrustClass, touched: &[String], files: u64, lines: u64) -> bool {
    !touched.is_empty()
        && scope_drift(&class.globs, touched).is_empty()
        && within_shape_limits(class, files, lines)
}

// ── actors ───────────────────────────────────────────────────────────────

/// The actor string a rung-A approval records (15A §2):
/// `trust:<class>@<evidence-hash>`, the evidence hash being the sha256 of
/// the evidence snapshot the graduation was computed from (the same hash
/// discipline as plan approval, `crate::plan::hash_body`).
pub fn trust_actor(class_name: &str, evidence_hash: &str) -> String {
    format!("trust:{class_name}@{evidence_hash}")
}

pub fn is_trust_actor(actor: &str) -> bool {
    actor.starts_with("trust:")
}

/// C-H4 (15A §7): **bot approval never counts as human**. A trust actor is
/// structurally non-human and can never satisfy a human-actor predicate —
/// it is rejected BEFORE any comparison, so even a pathological
/// configured-human equal to the trust string does not make it human.
/// 8A §6 tier-lowering and every other human-actor predicate stay
/// unreachable through the ladder. Test:
/// `trust_actor_is_structurally_non_human`.
pub fn actor_is_human(configured_human: &str, actor: &str) -> bool {
    !is_trust_actor(actor) && actor == configured_human
}

// ── evidence ─────────────────────────────────────────────────────────────

/// Per-class counters a graduation reads (15A §4/§6). Every field maps to
/// a store fact that already exists — the ladder collects nothing new:
///
/// - `merged_tasks`, `first_task_at`, `last_merge_at` — `Merged` events on
///   class tasks (12A §2);
/// - `regressions` — `OutcomeRegression` events within the watch window
///   (12A §2; repo `outcome_watch_days`, default 7, extended to 14d for
///   graduated classes);
/// - `drifts` — `ScopeDriftDetected` events, lifetime (`Store::drift_stats`
///   discipline, 8A §4);
/// - `flakes` — same-SHA `CiCompleted { green: false }` → `{ true }` pairs
///   (12A §2);
/// - `audit_draws`, `audit_failures` — the randomized S3* spot-audit channel
///   (`spot_audit_pass`, `factory-orchestrator` review.rs) joined to class
///   merges;
/// - `human_question_tasks` — tasks whose review routed a
///   `FindingClass::HumanQuestion` to the human (8A §2);
/// - `overhead_ratio` — the class verification-overhead ratio (A8; repo
///   ceiling default 3.0, `repo.rs`); `None` = no reading;
/// - `security_escalations` — 8A §5 security triggers on class tasks;
/// - `takeovers`, `rejections`, `explicit_revocations`, `tier_raises` —
///   15A §6 R6/R7 sources;
/// - `revocations`, `l1_held_since`, `branch_protection_acted` — rung B
///   inputs (15A §5).
///
/// The wiring that fills this struct is a future activation concern (15A
/// §10); the struct is the contract the predicates read.
#[derive(Debug, Clone, PartialEq)]
pub struct Evidence {
    /// First class task in the current evidence window. Fresh after any
    /// revocation — re-graduation counts only evidence recorded after it
    /// (15A §6, no snap-back).
    pub first_task_at: DateTime<Utc>,
    pub last_merge_at: Option<DateTime<Utc>>,
    /// Merged class tasks in the window (gate: ≥ `min_merged_tasks`).
    pub merged_tasks: u64,
    /// `OutcomeRegression` on class merges within the watch window
    /// (gate: 0; revocation R2).
    pub regressions: u64,
    /// `ScopeDriftDetected` on class tasks, lifetime (gate: 0; R3).
    pub drifts: u64,
    /// Same-SHA CI red→green pairs on class PRs (gate: 0; R5).
    pub flakes: u64,
    /// Spot audits that sampled the class (rung B: ≥ 3).
    pub audit_draws: u64,
    /// Blocking findings from those audits (gate: 0; R4).
    pub audit_failures: u64,
    /// Class tasks whose review routed a `HumanQuestion` to the human
    /// (rate gate: ≤ 10% of class tasks).
    pub human_question_tasks: u64,
    /// Class verification-overhead ratio; `None` = no reading ⇒ the gate
    /// fails closed (15A §4: absence is never permission).
    pub overhead_ratio: Option<f64>,
    /// 8A §5 security triggers on class tasks (R1).
    pub security_escalations: u64,
    /// `HumanTakeover` on class tasks (R6).
    pub takeovers: u64,
    /// `HumanRejection` escalations on class tasks (R6).
    pub rejections: u64,
    /// Explicit human revocations — future `factory trust revoke`;
    /// registry edit of the class table (R6).
    pub explicit_revocations: u64,
    /// Reviewer tier-raise requests on class tasks (R7).
    pub tier_raises: u64,
    /// Revocation events while standing (rung B: 0).
    pub revocations: u64,
    /// When the class last began holding L1 continuously (rung B: ≥ 90
    /// days).
    pub l1_held_since: Option<DateTime<Utc>>,
    /// The recorded human branch-protection act — the out-of-band GitHub
    /// ruleset change (rung B prerequisite, 15A §5).
    pub branch_protection_acted: bool,
}

/// The 15A first values (15A §4/§6) — tuning targets for the quarterly
/// regulator review, not frozen constants.
#[derive(Debug, Clone, PartialEq)]
pub struct Thresholds {
    /// ≥ 20 merged class tasks (window honesty).
    pub min_merged_tasks: u64,
    /// ≥ 90 days since the class's first task, whichever is later (window
    /// honesty).
    pub min_class_age_days: i64,
    /// ≥ 3 spot audits must have sampled the class before L2.
    pub min_audit_draws_for_l2: u64,
    /// ≥ 90 days at L1 with zero revocations before L2.
    pub min_l1_days_for_l2: i64,
    /// HumanQuestion rate ≤ 10% of class tasks.
    pub human_question_rate_max: f64,
    /// Verification-overhead ratio within the repo ceiling (default 3.0).
    pub overhead_ratio_max: f64,
    /// No class merges within 60 days ⇒ authority lapses (R9).
    pub staleness_days: i64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Thresholds {
            min_merged_tasks: 20,
            min_class_age_days: 90,
            min_audit_draws_for_l2: 3,
            min_l1_days_for_l2: 90,
            human_question_rate_max: 0.10,
            overhead_ratio_max: 3.0,
            staleness_days: 60,
        }
    }
}

fn days_between(from: DateTime<Utc>, to: DateTime<Utc>) -> i64 {
    to.signed_duration_since(from).num_days()
}

/// True iff the evidence earns `target` (15A §4–§5): **every gate, all of
/// them** — one dirty counter anywhere is not ready, and 19 merged tasks or
/// 89 days is not ready. `Rung::L0` is never "ready" (it is the default;
/// fail closed on a meaningless target). Tests:
/// `graduation_requires_every_gate`, `graduation_requires_window_honesty`,
/// and one test per gate (`graduation_requires_zero_regressions`, …).
pub fn graduation_ready(now: DateTime<Utc>, ev: &Evidence, th: &Thresholds, target: Rung) -> bool {
    match target {
        Rung::L0 => false,
        Rung::L1 => rung_a_gates(now, ev, th),
        Rung::L2 => rung_a_gates(now, ev, th) && rung_b_gates(now, ev, th),
    }
}

fn rung_a_gates(now: DateTime<Utc>, ev: &Evidence, th: &Thresholds) -> bool {
    ev.merged_tasks >= th.min_merged_tasks
        && days_between(ev.first_task_at, now) >= th.min_class_age_days
        && ev.regressions == 0
        && ev.drifts == 0
        && ev.flakes == 0
        && ev.audit_failures == 0
        && human_question_rate(ev) <= th.human_question_rate_max
        // No reading fails closed: the ladder must not save human minutes
        // by burning tokens it cannot show are controlled.
        && ev.overhead_ratio.is_some_and(|r| r <= th.overhead_ratio_max)
}

fn rung_b_gates(now: DateTime<Utc>, ev: &Evidence, th: &Thresholds) -> bool {
    ev.revocations == 0
        && ev
            .l1_held_since
            .is_some_and(|t| days_between(t, now) >= th.min_l1_days_for_l2)
        && ev.audit_draws >= th.min_audit_draws_for_l2
        && ev.branch_protection_acted
}

fn human_question_rate(ev: &Evidence) -> f64 {
    ev.human_question_tasks as f64 / ev.merged_tasks.max(1) as f64
}

/// Why a class drops to L0 (15A §6 rows R1–R7, R9). R8 (rules-changed) is
/// not evidence — it is [`reset_after_rules_change`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revocation {
    /// Any 8A §5 security trigger on a class task (R1). The task escalates
    /// through the existing path regardless; the class drop is mechanical.
    SecurityTrigger,
    /// `OutcomeRegression` within the (extended) window (R2).
    OutcomeRegression,
    /// `ScopeDriftDetected` on a class task — the class predicate lied
    /// (R3).
    ScopeDrift,
    /// Blocking finding from a spot audit of a class merge (R4).
    AuditBlockingFinding,
    /// Same-SHA CI flake — the class's CI signal is not trustworthy (R5).
    CiFlake,
    /// `HumanTakeover` on a class task (R6).
    HumanTakeover,
    /// `HumanRejection` escalation on a class task (R6).
    HumanRejection,
    /// Explicit human revocation (R6).
    ExplicitRevocation,
    /// Reviewer tier-raise — the class was wrong about this task (R7).
    ReviewerTierRaise,
    /// Staleness lapse (R9): no class merges within the staleness window —
    /// "absence is never permission".
    StalenessLapsed,
}

/// The first 15A §6 trigger the evidence fires, if any. Pure: the caller (a
/// future wiring) applies it to standing authority only — a class already
/// at L0 has nothing to revoke, and task-level anomalies always park to the
/// human exactly as today (15A §8.1: aggregate evidence changes authority,
/// never the fate of an individual task). R9 fails closed on a missing
/// reading: a standing class with no `last_merge_at` has lapsed. Tests:
/// `revokes_on_*` (one per row) and `lapses_on_staleness`.
pub fn revoked_now(now: DateTime<Utc>, ev: &Evidence, th: &Thresholds) -> Option<Revocation> {
    if ev.security_escalations > 0 {
        return Some(Revocation::SecurityTrigger);
    }
    if ev.regressions > 0 {
        return Some(Revocation::OutcomeRegression);
    }
    if ev.drifts > 0 {
        return Some(Revocation::ScopeDrift);
    }
    if ev.audit_failures > 0 {
        return Some(Revocation::AuditBlockingFinding);
    }
    if ev.flakes > 0 {
        return Some(Revocation::CiFlake);
    }
    if ev.takeovers > 0 {
        return Some(Revocation::HumanTakeover);
    }
    if ev.rejections > 0 {
        return Some(Revocation::HumanRejection);
    }
    if ev.explicit_revocations > 0 {
        return Some(Revocation::ExplicitRevocation);
    }
    if ev.tier_raises > 0 {
        return Some(Revocation::ReviewerTierRaise);
    }
    match ev.last_merge_at {
        None => Some(Revocation::StalenessLapsed),
        Some(t) if days_between(t, now) >= th.staleness_days => Some(Revocation::StalenessLapsed),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, m: u32, d: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, 0, 0, 0).unwrap()
    }

    /// Fixed clock: tests pin exact window boundaries, never `Utc::now()`.
    fn now() -> DateTime<Utc> {
        at(2026, 12, 16)
    }

    fn class(globs: &[&str]) -> TrustClass {
        TrustClass {
            name: "repo-docs".to_string(),
            globs: globs.iter().map(|g| g.to_string()).collect(),
            max_files: 5,
            max_lines: 400,
            tier: RiskTier::Tier1,
        }
    }

    /// A class at rung A's doorstep: window honest (25 tasks, 349 days),
    /// every counter clean, last merge 15 days ago (within staleness).
    fn clean() -> Evidence {
        Evidence {
            first_task_at: at(2026, 1, 1),
            last_merge_at: Some(at(2026, 12, 1)),
            merged_tasks: 25,
            regressions: 0,
            drifts: 0,
            flakes: 0,
            audit_draws: 0,
            audit_failures: 0,
            human_question_tasks: 0,
            overhead_ratio: Some(1.5),
            security_escalations: 0,
            takeovers: 0,
            rejections: 0,
            explicit_revocations: 0,
            tier_raises: 0,
            revocations: 0,
            l1_held_since: None,
            branch_protection_acted: false,
        }
    }

    // ── 15A §3: class validity ───────────────────────────────────────────

    #[test]
    fn class_intersecting_protected_paths_is_invalid() {
        let protected = [
            "docs/specs/**".to_string(),
            "crates/factory-core/**".to_string(),
            "config/repos.toml".to_string(),
        ];
        // Class glob covers a protected glob.
        assert!(matches!(
            class_validity(&class(&["docs/**"]), &protected),
            Err(ClassInvalid::ProtectedOverlap { .. })
        ));
        // Protected glob covers the class glob.
        assert!(matches!(
            class_validity(&class(&["docs/specs/**"]), &protected),
            Err(ClassInvalid::ProtectedOverlap { .. })
        ));
        // Exact protected path under the class prefix.
        assert!(matches!(
            class_validity(&class(&["config/**"]), &protected),
            Err(ClassInvalid::ProtectedOverlap { .. })
        ));
        // Same glob twice.
        assert!(matches!(
            class_validity(&class(&["docs/specs/**"]), &protected),
            Err(ClassInvalid::ProtectedOverlap { .. })
        ));
        // Disjoint class stays valid.
        assert!(class_validity(&class(&["docs/onboarding/**"]), &protected).is_ok());
        assert!(class_validity(
            &class(&["crates/factory-cli/**", "review-guide/**"]),
            &protected
        )
        .is_ok());
    }

    #[test]
    fn tier_two_or_above_class_is_invalid() {
        let mut c = class(&["docs/onboarding/**"]);
        c.tier = RiskTier::Tier2;
        assert_eq!(
            class_validity(&c, &[]),
            Err(ClassInvalid::NotTier1(RiskTier::Tier2))
        );
        c.tier = RiskTier::Tier3;
        assert_eq!(
            class_validity(&c, &[]),
            Err(ClassInvalid::NotTier1(RiskTier::Tier3))
        );
        c.tier = RiskTier::Tier1;
        assert!(class_validity(&c, &[]).is_ok());
    }

    #[test]
    fn unprovable_glob_shape_is_invalid() {
        // Shapes whose disjointness from protected paths the existing
        // matcher cannot prove: load failures, never accepted knobs.
        for bad in [
            "**/*.rs",
            "*",
            "**",
            "docs/*",
            "docs/**/x",
            "docs/*/x/**",
            "",
        ] {
            assert!(
                matches!(
                    class_validity(&class(&[bad]), &[]),
                    Err(ClassInvalid::GlobShape(_))
                ),
                "glob {bad:?} must be a load failure"
            );
        }
        // Exact paths and <prefix>/** are the decidable shapes.
        assert!(class_validity(&class(&["docs/onboarding/**"]), &[]).is_ok());
        assert!(class_validity(&class(&["README.md"]), &[]).is_ok());
        // Empty inputs are load failures too.
        assert_eq!(
            class_validity(&class(&[]), &[]),
            Err(ClassInvalid::EmptyGlobs)
        );
        let mut no_name = class(&["docs/onboarding/**"]);
        no_name.name = String::new();
        assert_eq!(class_validity(&no_name, &[]), Err(ClassInvalid::EmptyName));
    }

    #[test]
    fn class_membership_and_shape_limits() {
        let c = class(&["docs/onboarding/**"]);
        assert!(class_membership(
            &c,
            &["docs/onboarding/a.md".to_string()],
            1,
            10
        ));
        // One path outside the class globs ⇒ not a member (scope_drift
        // machinery, class globs as the scope).
        assert!(!class_membership(
            &c,
            &["docs/onboarding/a.md".to_string(), "README.md".to_string()],
            2,
            20
        ));
        // An empty touched set is not membership.
        assert!(!class_membership(&c, &[], 0, 0));
        // Shape limits are inclusive bounds.
        assert!(within_shape_limits(&c, 5, 400));
        assert!(!within_shape_limits(&c, 6, 400));
        assert!(!within_shape_limits(&c, 5, 401));
        assert!(!class_membership(
            &c,
            &["docs/onboarding/a.md".to_string()],
            6,
            10
        ));
    }

    // ── 15A §7: the trust actor is structurally non-human ────────────────

    #[test]
    fn trust_actor_is_structurally_non_human() {
        let a = trust_actor("repo-docs", "abc123");
        assert_eq!(a, "trust:repo-docs@abc123");
        assert!(is_trust_actor(&a));
        // Even a pathological configured-human equal to the trust string
        // does not make it human: rejected before any comparison.
        assert!(!actor_is_human(&a, &a));
        assert!(actor_is_human("operator", "operator"));
        assert!(!actor_is_human("operator", "trust:repo-docs@abc123"));
        assert!(!actor_is_human("uid:1000", "uid:1001"));
    }

    // ── 15A §4: graduation gates ─────────────────────────────────────────

    #[test]
    fn graduation_requires_window_honesty() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        // 25 tasks, 349 days: ready.
        assert!(graduation_ready(now, &ev, &th, Rung::L1));
        // 19 tasks ⇒ not ready, whatever the age.
        ev.merged_tasks = 19;
        assert!(!graduation_ready(now, &ev, &th, Rung::L1));
        ev.merged_tasks = 25;
        // 89 days since the first task ⇒ not ready.
        ev.first_task_at = at(2026, 9, 18);
        assert!(!graduation_ready(now, &ev, &th, Rung::L1));
        // 90 days ⇒ ready.
        ev.first_task_at = at(2026, 9, 17);
        assert!(graduation_ready(now, &ev, &th, Rung::L1));
        // A first task in the future (clock weirdness) fails closed.
        ev.first_task_at = at(2027, 1, 1);
        assert!(!graduation_ready(now, &ev, &th, Rung::L1));
    }

    #[test]
    fn graduation_requires_zero_regressions() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        assert!(graduation_ready(now, &ev, &th, Rung::L1));
        ev.regressions = 1;
        assert!(!graduation_ready(now, &ev, &th, Rung::L1));
    }

    #[test]
    fn graduation_requires_zero_drift() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        assert!(graduation_ready(now, &ev, &th, Rung::L1));
        ev.drifts = 1;
        assert!(!graduation_ready(now, &ev, &th, Rung::L1));
    }

    #[test]
    fn graduation_requires_zero_flakes() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        assert!(graduation_ready(now, &ev, &th, Rung::L1));
        ev.flakes = 1;
        assert!(!graduation_ready(now, &ev, &th, Rung::L1));
    }

    #[test]
    fn graduation_requires_clean_audits() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        // Rung A does not require draws — only zero blocking findings.
        assert!(graduation_ready(now, &ev, &th, Rung::L1));
        ev.audit_draws = 5;
        assert!(graduation_ready(now, &ev, &th, Rung::L1));
        ev.audit_failures = 1;
        assert!(!graduation_ready(now, &ev, &th, Rung::L1));
    }

    #[test]
    fn graduation_requires_low_human_question_rate() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        // 2/25 = 8% ≤ 10%.
        ev.human_question_tasks = 2;
        assert!(graduation_ready(now, &ev, &th, Rung::L1));
        // 3/25 = 12% > 10%.
        ev.human_question_tasks = 3;
        assert!(!graduation_ready(now, &ev, &th, Rung::L1));
    }

    #[test]
    fn graduation_requires_overhead_within_ceiling() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        ev.overhead_ratio = Some(3.0);
        assert!(graduation_ready(now, &ev, &th, Rung::L1));
        ev.overhead_ratio = Some(3.1);
        assert!(!graduation_ready(now, &ev, &th, Rung::L1));
    }

    #[test]
    fn overhead_reading_absent_fails_closed() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        ev.overhead_ratio = None;
        assert!(!graduation_ready(now, &ev, &th, Rung::L1));
    }

    #[test]
    fn graduation_requires_every_gate() {
        // The conjunction proof: all gates clean ⇒ ready; each gate
        // individually dirty ⇒ not ready. No single gate is sufficient.
        let (now, th) = (now(), Thresholds::default());
        let base = clean();
        assert!(graduation_ready(now, &base, &th, Rung::L1));
        let dirty: Vec<(&str, Evidence)> = vec![
            ("window (19 tasks)", {
                let mut e = clean();
                e.merged_tasks = 19;
                e
            }),
            ("window (89 days)", {
                let mut e = clean();
                e.first_task_at = at(2026, 9, 18);
                e
            }),
            ("regressions", {
                let mut e = clean();
                e.regressions = 1;
                e
            }),
            ("drifts", {
                let mut e = clean();
                e.drifts = 1;
                e
            }),
            ("flakes", {
                let mut e = clean();
                e.flakes = 1;
                e
            }),
            ("audit findings", {
                let mut e = clean();
                e.audit_failures = 1;
                e
            }),
            ("human-question rate", {
                let mut e = clean();
                e.human_question_tasks = 5;
                e
            }),
            ("overhead", {
                let mut e = clean();
                e.overhead_ratio = Some(99.0);
                e
            }),
        ];
        for (name, ev) in dirty {
            assert!(
                !graduation_ready(now, &ev, &th, Rung::L1),
                "gate {name:?} must be individually necessary"
            );
        }
        // L0 is never "ready" — the meaningless target fails closed.
        assert!(!graduation_ready(now, &base, &th, Rung::L0));
    }

    // ── 15A §5: rung B ───────────────────────────────────────────────────

    /// Rung A clean AND every rung B input satisfied (91 days at L1, 3
    /// audit draws, zero revocations, the human act recorded).
    fn rung_b_ready() -> Evidence {
        let mut ev = clean();
        ev.l1_held_since = Some(at(2026, 9, 16)); // 91 days before now()
        ev.audit_draws = 3;
        ev.branch_protection_acted = true;
        ev
    }

    #[test]
    fn rung_b_requires_ninety_days_at_l1_clean_and_human_act() {
        let (now, th) = (now(), Thresholds::default());
        let ev = rung_b_ready();
        assert!(graduation_ready(now, &ev, &th, Rung::L2));
        // A revocation while standing blocks L2.
        let mut e = ev.clone();
        e.revocations = 1;
        assert!(!graduation_ready(now, &e, &th, Rung::L2));
        // Under 90 days at L1 blocks L2.
        let mut e = ev.clone();
        e.l1_held_since = Some(at(2026, 10, 16)); // 61 days
        assert!(!graduation_ready(now, &e, &th, Rung::L2));
        // Never held L1 blocks L2.
        let mut e = ev.clone();
        e.l1_held_since = None;
        assert!(!graduation_ready(now, &e, &th, Rung::L2));
        // The human branch-protection act is a prerequisite, not optional.
        let mut e = ev.clone();
        e.branch_protection_acted = false;
        assert!(!graduation_ready(now, &e, &th, Rung::L2));
        // Rung A dirtiness still blocks L2 (rung B is strictly downstream).
        let mut e = ev.clone();
        e.regressions = 1;
        assert!(!graduation_ready(now, &e, &th, Rung::L2));
        // And rung A alone does not grant L2.
        let e = clean();
        assert!(!graduation_ready(now, &e, &th, Rung::L2));
    }

    #[test]
    fn rung_b_requires_three_audit_draws() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = rung_b_ready();
        ev.audit_draws = 2;
        assert!(!graduation_ready(now, &ev, &th, Rung::L2));
        ev.audit_draws = 3;
        assert!(graduation_ready(now, &ev, &th, Rung::L2));
    }

    // ── 15A §6: revocation, one test per table row ───────────────────────

    #[test]
    fn revokes_on_security_trigger() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        assert_eq!(revoked_now(now, &ev, &th), None);
        ev.security_escalations = 1;
        assert_eq!(
            revoked_now(now, &ev, &th),
            Some(Revocation::SecurityTrigger)
        );
    }

    #[test]
    fn revokes_on_outcome_regression() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        ev.regressions = 1;
        assert_eq!(
            revoked_now(now, &ev, &th),
            Some(Revocation::OutcomeRegression)
        );
    }

    #[test]
    fn revokes_on_scope_drift() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        ev.drifts = 1;
        assert_eq!(revoked_now(now, &ev, &th), Some(Revocation::ScopeDrift));
    }

    #[test]
    fn revokes_on_audit_blocking_finding() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        ev.audit_failures = 1;
        assert_eq!(
            revoked_now(now, &ev, &th),
            Some(Revocation::AuditBlockingFinding)
        );
    }

    #[test]
    fn revokes_on_ci_flake() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        ev.flakes = 1;
        assert_eq!(revoked_now(now, &ev, &th), Some(Revocation::CiFlake));
    }

    #[test]
    fn revokes_on_human_takeover() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        ev.takeovers = 1;
        assert_eq!(revoked_now(now, &ev, &th), Some(Revocation::HumanTakeover));
    }

    #[test]
    fn revokes_on_human_rejection() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        ev.rejections = 1;
        assert_eq!(revoked_now(now, &ev, &th), Some(Revocation::HumanRejection));
    }

    #[test]
    fn revokes_on_explicit_revocation() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        ev.explicit_revocations = 1;
        assert_eq!(
            revoked_now(now, &ev, &th),
            Some(Revocation::ExplicitRevocation)
        );
    }

    #[test]
    fn revokes_on_reviewer_tier_raise() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        ev.tier_raises = 1;
        assert_eq!(
            revoked_now(now, &ev, &th),
            Some(Revocation::ReviewerTierRaise)
        );
    }

    #[test]
    fn lapses_on_staleness() {
        let (now, th) = (now(), Thresholds::default());
        let mut ev = clean();
        // 15 days since the last merge: standing.
        assert_eq!(revoked_now(now, &ev, &th), None);
        // 59 days: still standing.
        ev.last_merge_at = Some(at(2026, 10, 18));
        assert_eq!(revoked_now(now, &ev, &th), None);
        // 60 days: lapsed ("absence is never permission").
        ev.last_merge_at = Some(at(2026, 10, 17));
        assert_eq!(
            revoked_now(now, &ev, &th),
            Some(Revocation::StalenessLapsed)
        );
        // No merge reading at all fails closed: lapsed.
        ev.last_merge_at = None;
        assert_eq!(
            revoked_now(now, &ev, &th),
            Some(Revocation::StalenessLapsed)
        );
    }

    #[test]
    fn rules_change_resets_all_authority() {
        // R8: every standing authority maps to L0/L0 regardless of how
        // high it stood; re-graduation then needs a fresh full window.
        let reset = reset_after_rules_change();
        assert_eq!(
            reset,
            TrustAuthority {
                approval: Rung::L0,
                merge: Rung::L0
            }
        );
        assert!(!reset.is_standing());
        for approval in [Rung::L0, Rung::L1, Rung::L2] {
            for merge in [Rung::L0, Rung::L1, Rung::L2] {
                let authority = TrustAuthority { approval, merge };
                assert_eq!(
                    authority.is_standing(),
                    approval > Rung::L0 || merge > Rung::L0
                );
                let after = reset_after_rules_change();
                assert_eq!(after, reset);
                assert!(!after.is_standing());
                // The constructor keeps merge strictly downstream of
                // approval: L2 ⇒ both dials L2, never merge-only.
                assert_eq!(
                    TrustAuthority::for_rung(approval),
                    TrustAuthority {
                        approval,
                        merge: approval
                    }
                );
            }
        }
        assert!(TrustAuthority::for_rung(Rung::L2).is_standing());
        assert!(!TrustAuthority::for_rung(Rung::L0).is_standing());
    }
}
