//! The plan requirement matrix (P2 of the modulation plan,
//! `plans/pi-modulator-modulation-plan-2026-12-23.md` §3 "complexity-gated
//! test matrix"): the planner binds each `REQ-*` requirement to the
//! deterministic command that verifies it; this is the shared shape both
//! sides read — `factory-agent` parses it from the planner verdict,
//! `factory-orchestrator` renders it into the hash-bound plan body
//! (`## Requirements` / `## Shared Contracts` / `## Acceptance &
//! Verification`) and gates complex plans on it. Pure data + pure
//! functions: no IO.
//!
//! The gate's constants are the factory's own, not pi-modulator's: the
//! size threshold is the p75 of the production plan-length distribution
//! (104 `plan_versions` rows sampled 2026-12-24 — p50 ≈ 14.5K chars,
//! p75 ≈ 20K, p90 ≈ 26K), so the matrix is demanded of the complex
//! quartile, not of every plan. The requirement-count threshold keeps
//! pi-modulator's 5: the factory has no REQ distribution of its own yet
//! (zero pre-P2 plans carry `REQ-*`), and the count is the planner's own
//! structuring, so the source's value is the only prior available.

use serde::{Deserialize, Serialize};

/// Plans whose body exceeds this many characters are complex: they must
/// carry a `REQ-*` → check matrix. p75 of the production distribution
/// (see the module doc).
pub const PLAN_MATRIX_SIZE_CHARS: usize = 20_000;

/// Plans declaring more than this many distinct `REQ-*` ids are complex
/// even when short: the matrix is the structure that keeps a many-
/// requirement plan machine-checkable. pi-modulator's `junior_protocol`
/// constant (no factory-side distribution exists yet).
pub const PLAN_MATRIX_MIN_REQS: usize = 5;

/// One requirement-matrix row: the requirement it states plus the
/// deterministic command that verifies it. Mirrors [`crate::criterion::
/// CriterionCheck`]'s binding discipline — the row rides inside the
/// hash-bound plan body, so approving the plan approves exactly the
/// checks that bind the requirements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequirementRow {
    /// The requirement id: `REQ-` prefix + a non-empty suffix (`REQ-1`).
    /// [`valid_req_id`] is the shape contract; duplicates are a parse
    /// failure (the id is the row's key).
    pub id: String,
    /// What the change must do — one line, the requirement's prose.
    pub requirement: String,
    /// The deterministic command verifying the row (test, `grep`, CLI
    /// invocation, `test -f`): single line, non-empty. The implementer
    /// references the rows its checks verify; the reviewer judges the
    /// diff against them.
    pub check: String,
}

/// The `REQ-*` id shape: `REQ-` prefix followed by a non-empty
/// alphanumeric suffix. The parse side enforces it per row; the gate
/// scans plan bodies for the same shape to count the plan's own
/// requirement mentions.
pub fn valid_req_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("REQ-") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The distinct `REQ-*` ids mentioned anywhere in a plan body, in first-
/// appearance order. Hand-rolled scan (factory-core carries no regex
/// dependency — the `secret_patterns_in_text` precedent): `REQ-` followed
/// by the id charset, deduped, order-preserving.
pub fn req_ids_in(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let bytes = body.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if &bytes[i..i + 4] == b"REQ-" {
            let mut j = i + 4;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
            {
                j += 1;
            }
            if j > i + 4 {
                let id = &body[i..j];
                if !out.iter().any(|existing: &String| existing.as_str() == id) {
                    out.push(id.to_string());
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// The complexity gate (P2 deliverable 3): a plan over the size or
/// requirement threshold must carry a `REQ-*` → check mapping — every
/// `REQ-*` id the body mentions has a matrix row, and a complex plan with
/// no `REQ-*` anywhere still needs at least one row (the matrix is the
/// plan's verification structure, not optional once it is complex).
///
/// Returns `None` when the plan passes (not complex, or complex with a
/// complete mapping); `Some(note)` carries the refusal message naming the
/// missing loci (the same "cite the locus" discipline as the verdict
/// gates — the re-plan sees exactly what was missing).
pub fn plan_matrix_gate(body: &str, requirements: &[RequirementRow]) -> Option<String> {
    let ids = req_ids_in(body);
    let chars = body.chars().count();
    let complex = chars > PLAN_MATRIX_SIZE_CHARS || ids.len() > PLAN_MATRIX_MIN_REQS;
    if !complex {
        return None;
    }
    if ids.is_empty() {
        // No REQ mentions anywhere: complexity can only be the size
        // threshold (0 > MIN_REQS never fires), so the note says so.
        return Some(format!(
            "the plan is complex ({chars} chars > {PLAN_MATRIX_SIZE_CHARS}) but carries no \
             `REQ-*` anywhere: add a `requirements` matrix — rows of {{id: \"REQ-1\", \
             requirement, check}}, one deterministic check command per requirement (the \
             `## Requirements` / `## Acceptance & Verification` sections render from it inside \
             the plan hash)."
        ));
    }
    let missing: Vec<&str> = ids
        .iter()
        .filter(|id| !requirements.iter().any(|r| &r.id == *id))
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        return None;
    }
    Some(format!(
        "the plan mentions {} requirement(s) but the `requirements` matrix is missing rows for \
         {:?} — every `REQ-*` the plan states must map to a deterministic check command (id, \
         requirement, check).",
        ids.len(),
        missing
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, check: &str) -> RequirementRow {
        RequirementRow {
            id: id.into(),
            requirement: format!("the {id} behavior"),
            check: check.into(),
        }
    }

    #[test]
    fn requirement_row_serde_roundtrip() {
        let r = row("REQ-1", "cargo test --workspace");
        let json = serde_json::to_string(&r).unwrap();
        let back: RequirementRow = serde_json::from_str(&json).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn valid_req_id_accepts_the_contract_shape() {
        assert!(valid_req_id("REQ-1"));
        assert!(valid_req_id("REQ-gate-2"));
        assert!(!valid_req_id("REQ-"));
        assert!(
            !valid_req_id("REQ_a"),
            "the contract is the `REQ-` hyphen prefix"
        );
        assert!(!valid_req_id("req-1"));
        assert!(!valid_req_id("R-1"));
        assert!(!valid_req_id(""));
    }

    #[test]
    fn req_ids_scan_dedupes_and_preserves_order() {
        let body = "REQ-1 first, REQ-2 second, REQ-1 again, and REQ-10 after.";
        assert_eq!(
            req_ids_in(body),
            vec!["REQ-1".to_string(), "REQ-2".into(), "REQ-10".into()]
        );
        // A `REQ-` with no id suffix is not a mention.
        assert!(req_ids_in("REQ- and REQ.").is_empty());
    }

    #[test]
    fn simple_plans_pass_without_a_matrix() {
        // Under both thresholds and no REQ mentions: the gate is silent —
        // a short plan is never forced into the matrix shape.
        assert_eq!(plan_matrix_gate("## Plan\na short plan", &[]), None);
    }

    #[test]
    fn complex_plan_without_matrix_is_refused_naming_the_thresholds() {
        // Over the size threshold, no REQ anywhere: refusal cites the
        // matrix contract (the missing locus).
        let big = "x".repeat(PLAN_MATRIX_SIZE_CHARS + 1);
        let note = plan_matrix_gate(&big, &[]).expect("refused");
        assert!(
            note.contains("requirements"),
            "names the missing matrix: {note}"
        );
        // Over the requirement threshold even when short: 6 distinct ids.
        let many = "REQ-1 REQ-2 REQ-3 REQ-4 REQ-5 REQ-6".to_string();
        let note = plan_matrix_gate(&many, &[]).expect("refused");
        assert!(note.contains("REQ-6"), "names the untyped ids: {note}");
    }

    #[test]
    fn complex_plan_with_complete_matrix_passes() {
        let body = format!(
            "{}\n\n## Requirements\n\n- REQ-1: a\n  check: `t`\n- REQ-2: b\n  check: `t`",
            "x".repeat(PLAN_MATRIX_SIZE_CHARS + 1)
        );
        let reqs = vec![row("REQ-1", "t"), row("REQ-2", "t")];
        assert_eq!(plan_matrix_gate(&body, &reqs), None);
    }

    #[test]
    fn complex_plan_with_partial_matrix_is_refused_naming_missing_ids() {
        let body = "REQ-1 ok, REQ-2 missing, REQ-3 missing";
        let many = format!("{body} REQ-4 REQ-5 REQ-6");
        let note = plan_matrix_gate(&many, &[row("REQ-1", "t")]).expect("refused");
        assert!(note.contains("REQ-2") && note.contains("REQ-3"), "{note}");
        assert!(
            !note.contains("REQ-1\""),
            "covered ids are not listed: {note}"
        );
    }
}
