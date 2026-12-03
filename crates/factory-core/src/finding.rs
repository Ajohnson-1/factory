//! Reviewer findings: structured, SHA-bound, deduplicated (review 8A).

use serde::{Deserialize, Serialize};

/// Every finding is inspected against one frozen head SHA and must name the
/// reviewer and that SHA — a reviewer cannot approve or file against code it
/// did not inspect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub reviewer: String,
    pub head_sha: String,
    pub file: String,
    pub line: u32,
    pub severity: Severity,
    pub class: FindingClass,
    pub rationale: String,
    pub suggested_fix: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Minor,
    Major,
    Blocking,
    Security,
}

/// Reviewers must classify, not just complain: only `BlockingDefect` keeps
/// the round from closing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingClass {
    BlockingDefect,
    NonBlockingSuggestion,
    /// Needs human judgment; routed to the human, never to the implementer.
    HumanQuestion,
    /// Marked by the human after the fact; feeds the reviewer-accuracy dataset.
    FalsePositive,
    /// Filed by the maintainability reviewer (8A §6). Never blocks by class
    /// — like the sibling non-`BlockingDefect` classes it can only keep the
    /// round open through `Blocking`/`Security` severity (`blocks()`); the
    /// class itself routes items to the fix batch at its discretion.
    Maintainability,
}

impl Finding {
    /// Three reviewers reporting the same defect at the same site collapse to
    /// one work item; consolidation dedupes on this key.
    pub fn dedup_key(&self) -> String {
        format!(
            "{}:{}:{:?}:{}",
            self.head_sha, self.file, self.class, self.line
        )
    }

    pub fn blocks(&self) -> bool {
        matches!(self.class, FindingClass::BlockingDefect)
            || matches!(self.severity, Severity::Blocking | Severity::Security)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(reviewer: &str, file: &str, line: u32, class: FindingClass) -> Finding {
        Finding {
            reviewer: reviewer.into(),
            head_sha: "abc123".into(),
            file: file.into(),
            line,
            severity: Severity::Major,
            class,
            rationale: "r".into(),
            suggested_fix: None,
        }
    }

    #[test]
    fn same_defect_same_site_from_two_reviewers_dedupes() {
        let a = f(
            "correctness",
            "src/main.rs",
            42,
            FindingClass::BlockingDefect,
        );
        let b = f("security", "src/main.rs", 42, FindingClass::BlockingDefect);
        assert_eq!(a.dedup_key(), b.dedup_key());
    }

    #[test]
    fn different_class_or_site_is_not_a_dupe() {
        let a = f(
            "correctness",
            "src/main.rs",
            42,
            FindingClass::BlockingDefect,
        );
        let b = f(
            "correctness",
            "src/main.rs",
            43,
            FindingClass::BlockingDefect,
        );
        let c = f(
            "correctness",
            "src/main.rs",
            42,
            FindingClass::NonBlockingSuggestion,
        );
        assert_ne!(a.dedup_key(), b.dedup_key());
        assert_ne!(a.dedup_key(), c.dedup_key());
    }

    #[test]
    fn maintainability_findings_dedupe_and_do_not_auto_block() {
        // M5 P1: the maintainability class participates in consolidation
        // dedup exactly like the siblings — same site + same class from two
        // reviewers is one work item — and blocks only on severity, never
        // on class alone (8A §2's single rule covers it unchanged).
        let a = f(
            "maintainability",
            "src/lib.rs",
            12,
            FindingClass::Maintainability,
        );
        let b = f(
            "correctness",
            "src/lib.rs",
            12,
            FindingClass::Maintainability,
        );
        assert_eq!(a.dedup_key(), b.dedup_key());
        assert_ne!(
            a.dedup_key(),
            f(
                "maintainability",
                "src/lib.rs",
                12,
                FindingClass::NonBlockingSuggestion
            )
            .dedup_key(),
            "class is part of the key"
        );
        assert!(!a.blocks(), "class alone never blocks");
        let mut escalated = a.clone();
        escalated.severity = Severity::Blocking;
        assert!(escalated.blocks(), "severity rules treat it like siblings");
    }
}
