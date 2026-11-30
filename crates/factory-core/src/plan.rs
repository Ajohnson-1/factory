//! Versioned, hash-bound plans (review P0: approval must bind to something).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::tier::RiskTier;

/// Content hash binding approval to a plan body: sha256 hex over the exact
/// markdown. Approval carries this value; implementation that changes the
/// body changes the hash, so a stale approval is detectable.
pub fn hash_body(body_markdown: &str) -> String {
    let digest = Sha256::digest(body_markdown.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// An immutable plan version. Approval binds to `(id, hash)`: it is valid only
/// while the implementation stays inside the declared scope. The planner does
/// not push branches; the orchestrator stores this row, links the artifact
/// from the PR, and hands the approved version to the implementer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanVersion {
    pub id: u64,
    pub task_id: u64,
    /// Content hash of `body_markdown` (sha256 hex); approval carries it.
    pub hash: String,
    pub body_markdown: String,
    pub tier: RiskTier,
    /// Glob patterns of paths the change is allowed to touch.
    pub scope_paths: Vec<String>,
    /// Protected paths this plan explicitly declares it will modify
    /// (always Tier 3, human authorization required).
    pub protected_path_decls: Vec<String>,
    pub acceptance_criteria: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanApproval {
    pub plan_version_id: u64,
    pub hash: String,
    pub actor: String,
    pub at: DateTime<Utc>,
}

/// Material deviation = touched paths outside the declared scope (11A/8A).
/// Deterministic: no agent judgment involved.
pub fn scope_drift(scope_paths: &[String], touched: &[String]) -> Vec<String> {
    touched
        .iter()
        .filter(|path| !scope_paths.iter().any(|scope| path_in_scope(scope, path)))
        .cloned()
        .collect()
}

fn path_in_scope(scope: &str, path: &str) -> bool {
    if let Some(prefix) = scope.strip_suffix("/**") {
        path == prefix || path.starts_with(&format!("{prefix}/"))
    } else if scope.ends_with('/') {
        path.starts_with(scope)
    } else {
        glob_match(scope, path)
    }
}

/// Segment glob: `*` matches within a segment, `**` across segments.
fn glob_match(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').collect();
    let pth: Vec<&str> = path.split('/').collect();
    match_segments(&pat, &pth)
}

fn match_segments<'a>(pat: &[&'a str], pth: &[&'a str]) -> bool {
    match (pat.first(), pth.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            // `**` eats zero or more segments.
            match_segments(&pat[1..], pth) || (!pth.is_empty() && match_segments(pat, &pth[1..]))
        }
        (Some(seg), Some(part)) => {
            let ok = if seg.contains('*') {
                segment_star(seg, part)
            } else {
                *seg == *part
            };
            ok && match_segments(&pat[1..], &pth[1..])
        }
        _ => false,
    }
}

fn segment_star(pattern: &str, segment: &str) -> bool {
    // Single-segment wildcard: `*` matches any run of chars in one segment.
    let mut rest = segment;
    let parts: Vec<&str> = pattern.split('*').collect();
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        match (i == 0, i == parts.len() - 1) {
            (true, _) => {
                let Some(s) = rest.strip_prefix(part) else {
                    return false;
                };
                rest = s;
            }
            (_, true) => {
                return rest.ends_with(part) && !rest[..rest.len() - part.len()].contains('/')
            }
            _ => {
                let Some(idx) = rest.find(part) else {
                    return false;
                };
                if rest[..idx].contains('/') {
                    return false;
                }
                rest = &rest[idx + part.len()..];
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn touched_paths_inside_scope_produce_no_drift() {
        let scope = s(&["src/api/**", "docs/plan-*.md"]);
        let touched = s(&["src/api/routes.rs", "src/api/mod.rs", "docs/plan-42.md"]);
        assert!(scope_drift(&scope, &touched).is_empty());
    }

    #[test]
    fn the_migration_surprise_is_drift() {
        // The review's example: approved "add a field to an API response",
        // implementer adds a migration file.
        let scope = s(&["src/api/**"]);
        let touched = s(&["src/api/resp.rs", "migrations/0002_add_field.sql"]);
        assert_eq!(
            scope_drift(&scope, &touched),
            s(&["migrations/0002_add_field.sql"])
        );
    }

    #[test]
    fn hash_body_matches_known_sha256_vectors() {
        // Stability vector: the binding hash must never drift, or stored
        // approvals silently unbind.
        assert_eq!(
            hash_body(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hash_body("hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(
            hash_body("## Plan\n\nDo the thing.\n"),
            "c2991058dc01cfb20c56799a0b036cfe9adc6772baa8e88740a5b8422a9a2e19"
        );
    }

    #[test]
    fn hash_body_is_deterministic_and_content_sensitive() {
        assert_eq!(hash_body("same body"), hash_body("same body"));
        assert_ne!(hash_body("same body"), hash_body("same body "));
    }
}
