//! Criterion-check vocabulary (8A §3, criterion evidence record): the
//! planner binds deterministic commands to acceptance criteria; this is
//! the shared shape both sides read — `factory-agent` parses it from the
//! planner verdict, `factory-orchestrator` renders it into the hash-bound
//! plan body and executes it against the pushed head, `factory-store`
//! records the results. Pure data + one pure mapping: no IO.

use serde::{Deserialize, Serialize};

/// One criterion check: the acceptance criterion it verifies — copied
/// verbatim from the plan's acceptance criteria, matching on the
/// execution side is trimmed exact text — plus the deterministic command
/// the orchestrator executes for it in the repo's check sandbox against
/// the pushed head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CriterionCheck {
    pub criterion: String,
    pub command: String,
}

/// Exit code → recorded status: only 0 passes; anything else fails.
/// Launch/exec errors become `"error"` at the call site — no exit code
/// exists there.
pub fn criterion_status(exit_code: i32) -> &'static str {
    if exit_code == 0 {
        "pass"
    } else {
        "fail"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn criterion_check_serde_roundtrip() {
        let c = CriterionCheck {
            criterion: "cargo test green".into(),
            command: "cargo test --workspace".into(),
        };
        let json = serde_json::to_string(&c).unwrap();
        let back: CriterionCheck = serde_json::from_str(&json).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn criterion_status_maps_exit_codes() {
        assert_eq!(criterion_status(0), "pass");
        assert_eq!(criterion_status(1), "fail");
        // Negative codes (signal death, docker's 128) fail too — only 0 passes.
        assert_eq!(criterion_status(-1), "fail");
    }
}
