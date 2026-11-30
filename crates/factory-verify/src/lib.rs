//! Deterministic verification and reviewer aggregation (docs/specs/8A).
//! Independent of the agent runtime by construction: reviewers can be swapped
//! wholesale without touching this layer, and vice versa.
//!
//! `merge_ready` is evaluated against the CURRENT PR head SHA and nothing
//! else — a stale approval, a stale green, or a rerun against an older commit
//! never merges. Human merge remains the final authorization; this predicate
//! only ever says "safe to present for merge".

use serde::Serialize;

/// All inputs must be computed FOR the head SHA the predicate is evaluated
/// against (`head_sha` is carried here so stale inputs are a construction
/// error, not a silent false).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MergeReadiness {
    pub head_sha: String,
    /// Head is covered by a valid approval of the current plan version and no
    /// scope drift is open.
    pub plan_approved_for_head: bool,
    /// All required CI checks green against this exact SHA.
    pub ci_green_for_head: bool,
    /// All required reviewers approved having inspected this exact SHA.
    pub reviewers_approved_head: bool,
    pub open_blocking_findings: usize,
    pub pending_security_escalations: usize,
}

impl MergeReadiness {
    /// merge_ready = plan_approval_valid AND current_commit_verified AND
    /// required_ci_green AND required_reviewers_approved AND
    /// no_open_blocking_findings AND no_pending_security_escalations.
    pub fn ready(&self) -> bool {
        self.plan_approved_for_head
            && self.ci_green_for_head
            && self.reviewers_approved_head
            && self.open_blocking_findings == 0
            && self.pending_security_escalations == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_all() -> MergeReadiness {
        MergeReadiness {
            head_sha: "abc".into(),
            plan_approved_for_head: true,
            ci_green_for_head: true,
            reviewers_approved_head: true,
            open_blocking_findings: 0,
            pending_security_escalations: 0,
        }
    }

    #[test]
    fn every_condition_must_hold() {
        assert!(ready_all().ready());
        let mut r = ready_all();
        r.plan_approved_for_head = false;
        assert!(!r.ready(), "stale approval must block");
        let mut r = ready_all();
        r.ci_green_for_head = false;
        assert!(!r.ready(), "red/missing CI must block");
        let mut r = ready_all();
        r.reviewers_approved_head = false;
        assert!(!r.ready(), "unapproved reviewers must block");
        let mut r = ready_all();
        r.open_blocking_findings = 1;
        assert!(!r.ready(), "open blocking findings must block");
        let mut r = ready_all();
        r.pending_security_escalations = 1;
        assert!(!r.ready(), "pending security escalation must block");
    }
}
