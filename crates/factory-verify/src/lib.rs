//! Deterministic verification and reviewer aggregation (docs/specs/8A).
//! Independent of the agent runtime by construction: reviewers can be swapped
//! wholesale without touching this layer, and vice versa.
//!
//! `merge_ready` is evaluated against the CURRENT PR head SHA and nothing
//! else — a stale approval, a stale green, or a rerun against an older commit
//! never merges. Human merge remains the final authorization; this predicate
//! only ever says "safe to present for merge".

use std::collections::HashSet;

use factory_core::finding::{Finding, FindingClass};
use factory_core::plan::scope_drift;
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

/// One consolidated review round (8A §2): the deduped set plus the routing
/// the orchestrator acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consolidation {
    /// Findings deduped by `Finding::dedup_key` (first wins).
    pub unique: Vec<Finding>,
    /// Count of `unique` whose `blocks()` is true — the same predicate the
    /// store's `open_blocking_count` applies, so both numbers always agree.
    pub blocking: usize,
    /// Needs human judgment; never part of the fix batch.
    pub questions: Vec<Finding>,
    /// Optional items for the fix batch.
    pub suggestions: Vec<Finding>,
}

/// Pure round consolidation (8A §2): dedupe, `blocks()` count, route:
/// HumanQuestion → questions (human, never the fix batch); blocking →
/// blocking; everything else → suggestions (optional items for the fix
/// batch). A HumanQuestion that `blocks()` (e.g. severity `security`) is
/// counted in `blocking` and carried in `questions`, never in `suggestions`.
pub fn consolidate(findings: &[Finding]) -> Consolidation {
    let mut seen: HashSet<String> = HashSet::new();
    let mut unique: Vec<Finding> = Vec::new();
    for f in findings {
        if seen.insert(f.dedup_key()) {
            unique.push(f.clone());
        }
    }
    let blocking = unique.iter().filter(|f| f.blocks()).count();
    let mut questions = Vec::new();
    let mut suggestions = Vec::new();
    for f in &unique {
        match f.class {
            FindingClass::HumanQuestion => questions.push(f.clone()),
            _ if f.blocks() => {} // counted; mandatory fix-batch item, not a suggestion
            _ => suggestions.push(f.clone()),
        }
    }
    Consolidation {
        unique,
        blocking,
        questions,
        suggestions,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecurityTrigger {
    /// Secret-shaped string on an ADDED diff line (payload: the match).
    SecretInDiff(String),
    /// Touched path matched a protected-path pattern (payload: the path).
    ProtectedPath(String),
    /// Touched path has an auth/crypto-class segment (payload: the path).
    AuthCryptoPath(String),
}

/// Deterministic security-escalation triggers (8A §5 subset enforced NOW;
/// new-dep and egress triggers land with M4's CI re-check):
/// - SecretInDiff: secret-shaped strings added in the diff (patterns:
///   `gh[pousr]_[A-Za-z0-9]{20,}`, `github_pat_[A-Za-z0-9_]{20,}`,
///   word-boundary `sk-[A-Za-z0-9_-]{16,}`, `AKIA[0-9A-Z]{16}`,
///   `-----BEGIN [A-Z ]*PRIVATE KEY-----`,
///   `(?i)(api[_-]?key|secret|token|password|passwd)\s*[:=]\s*['"][^'"]{8,}`;
///   added lines ONLY (diff `+` lines)).
/// - ProtectedPath: scope_drift-style prefix/glob match of touched paths
///   vs protected_paths.
/// - AuthCryptoPath: touched path components matching
///   `auth|crypto|secrets|deploy|providers` (segment, case-insensitive).
pub fn security_triggers(
    diff_added: &str,
    touched: &[String],
    protected_paths: &[String],
) -> Vec<SecurityTrigger> {
    let mut out: Vec<SecurityTrigger> = Vec::new();
    for raw in diff_added.lines() {
        // '+' content lines only: context lines (' '), deletions ('-') and
        // the '+++' file header carry nothing newly added to the head.
        if !raw.starts_with('+') || raw.starts_with("+++") {
            continue;
        }
        if let Some(m) = secret_on_added_line(&raw[1..]) {
            push_unique(&mut out, SecurityTrigger::SecretInDiff(m));
        }
    }
    for path in touched {
        if protected_paths
            .iter()
            .any(|pat| matches_protected(pat, path))
        {
            push_unique(&mut out, SecurityTrigger::ProtectedPath(path.clone()));
        }
    }
    for path in touched {
        if path
            .split('/')
            .any(|seg| AUTH_SEGMENTS.iter().any(|a| seg.eq_ignore_ascii_case(a)))
        {
            push_unique(&mut out, SecurityTrigger::AuthCryptoPath(path.clone()));
        }
    }
    out
}

const AUTH_SEGMENTS: [&str; 5] = ["auth", "crypto", "secrets", "deploy", "providers"];

fn push_unique(out: &mut Vec<SecurityTrigger>, t: SecurityTrigger) {
    if !out.contains(&t) {
        out.push(t);
    }
}

/// Same prefix/glob semantics as plan scope enforcement: a protected
/// pattern matches exactly the paths that are NOT drift against it.
fn matches_protected(pattern: &str, path: &str) -> bool {
    scope_drift(&[pattern.to_string()], &[path.to_string()]).is_empty()
}

/// The CI-facing declaration marker (`scripts/check_pr_policy.py` splits
/// PR bodies on exactly this line; the daemon-side bodies must carry it).
pub const PROTECTED_DECL_MARKER: &str = "Protected paths:";

/// The registry patterns hit by at least one of `paths` (registry order,
/// deduped). The CI judge demands every MATCHED PATTERN after the
/// `Protected paths:` marker, not the touched paths — `deploy/**` is not a
/// substring of `deploy/docker-compose.yml` — so this list, not the file
/// names, is the declaration payload of any daemon-generated body
/// (M4-review finding 6: the two sides spoke different languages and a
/// Tier-3 protected PR failed its own re-check).
pub fn matched_protected_patterns(paths: &[String], protected_paths: &[String]) -> Vec<String> {
    let mut hit: Vec<String> = Vec::new();
    for pat in protected_paths {
        if paths.iter().any(|p| matches_protected(pat, p)) && !hit.iter().any(|h| h == pat) {
            hit.push(pat.clone());
        }
    }
    hit
}

/// The pre-PR protected-path gate (docs/specs/11A §3, 8A §4): touched paths
/// that hit a registry `protected_paths` pattern but are covered by NO
/// pattern in `declared` — the approved plan version's
/// `protected_path_decls` (stored in `plan_versions`, OUTSIDE the worktree,
/// so the implementation cannot relax its own judge). Matching uses the
/// exact `matches_protected` prefix/glob semantics as the post-PR security
/// trigger; output preserves `touched` order and is deduped. A non-empty
/// result revokes the approval binding for the delta BEFORE the daemon
/// push: no PR is ever opened for an undeclared protected touch.
pub fn undeclared_protected(
    touched: &[String],
    protected_paths: &[String],
    declared: &[String],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for path in touched {
        let hits_protected = protected_paths
            .iter()
            .any(|pat| matches_protected(pat, path));
        if !hits_protected {
            continue;
        }
        let covered = declared.iter().any(|pat| matches_protected(pat, path));
        if covered {
            continue;
        }
        if !out.iter().any(|seen| seen == path) {
            out.push(path.clone());
        }
    }
    out
}

/// Hand-rolled matchers for the 8A §5 secret patterns (the `regex` crate is
/// not a dependency here, and none is added):
/// `gh[pousr]_[A-Za-z0-9]{20,}`, `github_pat_[A-Za-z0-9_]{20,}`,
/// `sk-[A-Za-z0-9_-]{16,}`, `AKIA[0-9A-Z]{16}`,
/// `-----BEGIN [A-Z ]*PRIVATE KEY-----`,
/// `(?i)(api[_-]?key|secret|token|password|passwd)\s*[:=]\s*['"][^'"]{8,}`.
/// The fine-grained prefix matters forensically: the factory's OWN
/// daemon credential is `github_pat_`-shaped, so a diff carrying one
/// must trip this gate exactly like a classic `ghp_` token (2026-12-11
/// audit: both shapes now in the pre-push scan and the review triggers).
fn secret_on_added_line(line: &str) -> Option<String> {
    match_gh_token(line)
        .or_else(|| match_github_pat(line))
        .or_else(|| match_sk_token(line))
        .or_else(|| match_aws_key(line))
        .or_else(|| match_private_key(line))
        .or_else(|| match_secret_kv(line))
}

/// Whole-text twin of the added-line scan, for pre-push file-content
/// checks: every pattern hit on every line, deduped in first-hit order.
/// Callers must not log the returned matches (they ARE the secrets);
/// report counts/labels instead.
pub fn secret_patterns_in_text(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(m) = secret_on_added_line(line) {
            if !out.contains(&m) {
                out.push(m);
            }
        }
    }
    out
}

fn match_github_pat(line: &str) -> Option<String> {
    const PREFIX: &[u8] = b"github_pat_";
    let b = line.as_bytes();
    let mut i = 0;
    while i + PREFIX.len() <= b.len() {
        if &b[i..i + PREFIX.len()] == PREFIX {
            let mut j = i + PREFIX.len();
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            if j - (i + PREFIX.len()) >= 20 {
                return Some(line[i..j].to_string());
            }
        }
        i += 1;
    }
    None
}

fn match_sk_token(line: &str) -> Option<String> {
    let b = line.as_bytes();
    let mut i = 0;
    while i + 3 <= b.len() {
        // Boundary (PR #34 review): real keys are never preceded by an
        // alphanumeric — `risk-assessment-tooling` contains `sk-` but
        // is no key. Require start-of-line or a non-alphanumeric byte.
        if b[i] == b's'
            && b[i + 1] == b'k'
            && b[i + 2] == b'-'
            && (i == 0 || !b[i - 1].is_ascii_alphanumeric())
        {
            let mut j = i + 3;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'-') {
                j += 1;
            }
            if j - (i + 3) >= 16 {
                return Some(line[i..j].to_string());
            }
        }
        i += 1;
    }
    None
}

fn match_gh_token(line: &str) -> Option<String> {
    let b = line.as_bytes();
    let mut i = 0;
    while i + 4 <= b.len() {
        if b[i] == b'g'
            && b[i + 1] == b'h'
            && b[i + 3] == b'_'
            && matches!(b[i + 2], b'p' | b'o' | b'u' | b's' | b'r')
        {
            let mut j = i + 4;
            while j < b.len() && b[j].is_ascii_alphanumeric() {
                j += 1;
            }
            if j - (i + 4) >= 20 {
                return Some(line[i..j].to_string());
            }
        }
        i += 1;
    }
    None
}

fn match_aws_key(line: &str) -> Option<String> {
    let b = line.as_bytes();
    let mut i = 0;
    while i + 20 <= b.len() {
        if &b[i..i + 4] == b"AKIA"
            && b[i + 4..i + 20]
                .iter()
                .all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
        {
            return Some(line[i..i + 20].to_string());
        }
        i += 1;
    }
    None
}

fn match_private_key(line: &str) -> Option<String> {
    const HEAD: &str = "-----BEGIN ";
    const TAIL: &str = "PRIVATE KEY-----";
    let mut at = 0;
    while let Some(hit) = line[at..].find(HEAD) {
        let i = at + hit;
        let rest = &line[i + HEAD.len()..];
        if let Some(j) = rest.find(TAIL) {
            if rest[..j]
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c == b' ')
            {
                return Some(line[i..i + HEAD.len() + j + TAIL.len()].to_string());
            }
        }
        at = i + 1;
    }
    None
}

/// `(?i)(api[_-]?key|secret|token|password|passwd)` alternatives, longest-optional
/// form first.
const SECRET_KV_KEYS: [&str; 7] = [
    "api_key", "api-key", "apikey", "secret", "token", "password", "passwd",
];

fn match_secret_kv(line: &str) -> Option<String> {
    let b = line.as_bytes();
    let low: Vec<u8> = b.iter().map(|c| c.to_ascii_lowercase()).collect();
    for i in 0..low.len() {
        for key in SECRET_KV_KEYS {
            if !low[i..].starts_with(key.as_bytes()) {
                continue;
            }
            if let Some(end) = quoted_secret_tail(b, i + key.len()) {
                return Some(line[i..end].to_string());
            }
        }
    }
    None
}

/// `\s*[:=]\s*['"][^'"]{8,}` after a keyword; returns the index just past
/// the quoted run, or None if the tail does not match.
fn quoted_secret_tail(b: &[u8], mut j: usize) -> Option<usize> {
    while j < b.len() && b[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= b.len() || (b[j] != b':' && b[j] != b'=') {
        return None;
    }
    j += 1;
    while j < b.len() && b[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= b.len() || (b[j] != b'\'' && b[j] != b'"') {
        return None;
    }
    let start = j + 1;
    let mut k = start;
    while k < b.len() && b[k] != b'\'' && b[k] != b'"' {
        k += 1;
    }
    if k - start >= 8 {
        Some(k)
    } else {
        None
    }
}

/// One construction point for the predicate inputs (CLI status +
/// orchestrator share it).
pub fn readiness(
    head_sha: String,
    plan_approved_for_head: bool,
    ci_green_for_head: bool,
    reviewers_approved_head: bool,
    open_blocking_findings: usize,
    pending_security_escalations: usize,
) -> MergeReadiness {
    MergeReadiness {
        head_sha,
        plan_approved_for_head,
        ci_green_for_head,
        reviewers_approved_head,
        open_blocking_findings,
        pending_security_escalations,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::finding::Severity;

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

    fn f(
        reviewer: &str,
        sha: &str,
        file: &str,
        line: u32,
        severity: Severity,
        class: FindingClass,
    ) -> Finding {
        Finding {
            reviewer: reviewer.into(),
            head_sha: sha.into(),
            file: file.into(),
            line,
            severity,
            class,
            rationale: "r".into(),
            suggested_fix: None,
        }
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn same_site_same_class_collapses_across_reviewers_first_wins() {
        let found = consolidate(&[
            f(
                "correctness",
                "abc",
                "src/a.rs",
                10,
                Severity::Major,
                FindingClass::BlockingDefect,
            ),
            f(
                "security",
                "abc",
                "src/a.rs",
                10,
                Severity::Blocking,
                FindingClass::BlockingDefect,
            ),
            f(
                "qa",
                "abc",
                "src/a.rs",
                10,
                Severity::Info,
                FindingClass::BlockingDefect,
            ),
        ]);
        assert_eq!(
            found.unique.len(),
            1,
            "same sha+file+line+class = one work item"
        );
        assert_eq!(
            found.unique[0].reviewer, "correctness",
            "first reviewer wins"
        );
    }

    #[test]
    fn different_class_or_sha_does_not_collapse() {
        let found = consolidate(&[
            f(
                "correctness",
                "abc",
                "src/a.rs",
                10,
                Severity::Major,
                FindingClass::BlockingDefect,
            ),
            f(
                "security",
                "abc",
                "src/a.rs",
                10,
                Severity::Minor,
                FindingClass::NonBlockingSuggestion,
            ),
            f(
                "qa",
                "def",
                "src/a.rs",
                10,
                Severity::Major,
                FindingClass::BlockingDefect,
            ),
        ]);
        assert_eq!(
            found.unique.len(),
            3,
            "different class or sha = distinct findings"
        );
    }

    #[test]
    fn blocking_count_routes_questions_and_suggestions() {
        let blocking_a = f(
            "correctness",
            "abc",
            "src/a.rs",
            1,
            Severity::Major,
            FindingClass::BlockingDefect,
        );
        let blocking_b = f(
            "security",
            "abc",
            "src/b.rs",
            2,
            Severity::Security,
            FindingClass::NonBlockingSuggestion,
        );
        let suggestion = f(
            "correctness",
            "abc",
            "src/c.rs",
            3,
            Severity::Minor,
            FindingClass::NonBlockingSuggestion,
        );
        let question = f(
            "security",
            "abc",
            "src/d.rs",
            4,
            Severity::Info,
            FindingClass::HumanQuestion,
        );
        let found = consolidate(&[
            blocking_a.clone(),
            blocking_b.clone(),
            suggestion.clone(),
            question.clone(),
        ]);
        assert_eq!(found.unique.len(), 4);
        assert_eq!(found.blocking, 2, "blocks() count drives blocking");
        assert_eq!(found.questions, vec![question]);
        assert_eq!(found.suggestions, vec![suggestion]);
        assert!(!found
            .suggestions
            .iter()
            .any(|x| x.class == FindingClass::HumanQuestion));
    }

    #[test]
    fn human_question_never_lands_in_suggestions_even_when_blocking() {
        // A question with severity `security` still counts toward the
        // blocks()-count (same predicate as `open_blocking_count`) but is
        // routed to the human, never to the fix batch.
        let q = f(
            "security",
            "abc",
            "src/a.rs",
            1,
            Severity::Security,
            FindingClass::HumanQuestion,
        );
        let found = consolidate(std::slice::from_ref(&q));
        assert_eq!(found.blocking, 1);
        assert_eq!(found.questions, vec![q]);
        assert!(
            found.suggestions.is_empty(),
            "questions are never fix-batch suggestions"
        );
    }

    #[test]
    fn maintainability_severity_blocks_class_alone_never_blocks() {
        // Same rule as every sibling class: only the blocking severities
        // (`Blocking`/`Security`) gate the round; the `Maintainability`
        // class itself routes to the fix batch, never blocks.
        let blocking_by_severity = f(
            "maintainability",
            "abc",
            "src/a.rs",
            1,
            Severity::Blocking,
            FindingClass::Maintainability,
        );
        let found = consolidate(std::slice::from_ref(&blocking_by_severity));
        assert_eq!(found.unique.len(), 1);
        assert_eq!(found.blocking, 1, "Blocking severity must count");
        assert!(found.suggestions.is_empty());
        let security_sev = f(
            "maintainability",
            "abc",
            "src/b.rs",
            2,
            Severity::Security,
            FindingClass::Maintainability,
        );
        assert_eq!(consolidate(&[security_sev]).blocking, 1);
        let same_site_major = f(
            "maintainability",
            "abc",
            "src/a.rs",
            1,
            Severity::Major,
            FindingClass::Maintainability,
        );
        let found = consolidate(&[same_site_major]);
        assert_eq!(found.blocking, 0, "class alone must never block");
        assert_eq!(
            found.suggestions.len(),
            1,
            "non-blocking maintainability is a fix-batch suggestion"
        );
    }

    #[test]
    fn maintainability_finding_stays_distinct_from_defect_at_same_site() {
        // Dedup key is `head_sha:file:class:line`: the SAME site reported by
        // three reviewers in TWO classes stays two work items; only the
        // same-class repeats collapse.
        let found = consolidate(&[
            f(
                "correctness",
                "abc",
                "src/a.rs",
                10,
                Severity::Major,
                FindingClass::BlockingDefect,
            ),
            f(
                "maintainability",
                "abc",
                "src/a.rs",
                10,
                Severity::Major,
                FindingClass::Maintainability,
            ),
            f(
                "security",
                "abc",
                "src/a.rs",
                10,
                Severity::Minor,
                FindingClass::BlockingDefect,
            ),
        ]);
        assert_eq!(
            found.unique.len(),
            2,
            "different classes at one site are distinct items"
        );
        assert!(found
            .unique
            .iter()
            .any(|x| x.class == FindingClass::Maintainability && x.reviewer == "maintainability"));
        assert!(found
            .unique
            .iter()
            .any(|x| x.class == FindingClass::BlockingDefect && x.reviewer == "correctness"));
        assert_eq!(found.blocking, 1, "only the defect class blocks here");
    }

    /// The store-side `reviewers_approved(task, head, required)` predicate,
    /// modeled at verify level: reviewers are plain registry strings and a
    /// MISSING verdict is never approval.
    fn reviewers_approved_for(
        required: &[&str],
        head: &str,
        verdicts: &[(&str, &str, bool)],
    ) -> bool {
        required.iter().all(|name| {
            verdicts
                .iter()
                .rev()
                .find(|(r, sha, _)| r == name && *sha == head)
                .is_some_and(|(_, _, approved)| *approved)
        })
    }

    #[test]
    fn tier2_required_set_with_maintainability_waits_for_its_verdict() {
        // Tier-2-style registry-driven required set including the
        // maintainability reviewer; the frozen head is "abc".
        let required = ["correctness", "security", "maintainability"];
        let complete = [("correctness", "abc", true), ("security", "abc", true)];
        let mut r = ready_all();
        r.head_sha = "abc".into();
        r.reviewers_approved_head = reviewers_approved_for(&required, "abc", &complete);
        assert!(!r.ready(), "missing maintainability verdict blocks");
        let with_maint = [
            ("correctness", "abc", true),
            ("security", "abc", true),
            ("maintainability", "abc", true),
        ];
        r.reviewers_approved_head = reviewers_approved_for(&required, "abc", &with_maint);
        assert!(r.ready(), "verdict for the exact frozen SHA flips it");
        // Maintainability approved for a STALE head never counts.
        let stale = [
            ("correctness", "abc", true),
            ("security", "abc", true),
            ("maintainability", "old", true),
        ];
        r.reviewers_approved_head = reviewers_approved_for(&required, "abc", &stale);
        assert!(!r.ready(), "approvals are bound to the exact head SHA");
        // An explicit maintainability REJECTION on the frozen head blocks.
        let rejected = [
            ("correctness", "abc", true),
            ("security", "abc", true),
            ("maintainability", "abc", false),
        ];
        assert!(!reviewers_approved_for(&required, "abc", &rejected));
    }

    #[test]
    fn secret_in_diff_fires_only_on_added_lines() {
        let added = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 @@\n- token = \"old00000000\"\n+ token = \"abc12345678\"\n context stays\n";
        let hits = security_triggers(added, &[], &[]);
        assert_eq!(hits.len(), 1);
        assert!(
            matches!(&hits[0], SecurityTrigger::SecretInDiff(m) if m.contains("abc12345678")),
            "added line must fire: {hits:?}"
        );
        // Same text, only as context or deletion: nothing was added.
        let context_only =
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n token = \"abc12345678\"\n";
        assert!(
            security_triggers(context_only, &[], &[]).is_empty(),
            "context line must not fire"
        );
        let deleted_only =
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +0,0 @@\n-token = \"abc12345678\"\n";
        assert!(
            security_triggers(deleted_only, &[], &[]).is_empty(),
            "deleted line must not fire"
        );
        // Prose word without the quoted assignment shape must not fire.
        let prose = "+++ b/docs/x.md\n@@\n+ the token is rotated quarterly per policy\n";
        assert!(
            security_triggers(prose, &[], &[]).is_empty(),
            "prose 'token' must not fire"
        );
    }

    #[test]
    fn secret_patterns_cover_gh_aws_and_pem_shapes() {
        // Fixture secrets are assembled dynamically (PR #34 review):
        // full-length literals in this file would self-trip the very
        // pre-push gate they exercise.
        let added = format!(
            "+++ b/secrets.go\n@@\n+const t = \"ghp_{}\"\n+aws = AKIA{}\n+{} RSA PRIVATE KEY-----\n",
            "012345678901234567890123456789",
            "0123456789ABCDEF",
            "-----BEGIN"
        );
        let hits = security_triggers(&added, &[], &[]);
        assert_eq!(
            hits.len(),
            3,
            "all three shapes fire independently: {hits:?}"
        );
        // Too short to be a secret: {20,}/{16}/{8,} thresholds must hold.
        let short = concat!(
            "+++ b/secrets.go\n",
            "@@\n",
            "+const t = \"ghp_0123456789\"\n",
            "+aws = AKIA0123\n",
            "+api_key = \"short\"\n",
        );
        assert!(
            security_triggers(short, &[], &[]).is_empty(),
            "sub-threshold shapes must not fire"
        );
    }

    #[test]
    fn secret_patterns_cover_fine_grained_pat_and_sk_shapes() {
        // 2026-12-11 audit: `github_pat_…` (the daemon credential's own
        // shape) and provider `sk-…` keys previously matched NOTHING —
        // a committed fine-grained PAT passed the secret gate silently.
        let added = format!(
            "+++\n+pat = \"github_pat_{}\"\n+key = \"sk-{}\"\n+passwd = \"{}\"\n",
            "11ABCDEFGHIJKLMN0aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789abcd",
            "abcdef0123456789ABCDEF0123",
            "hunter2hunter2"
        );
        let hits = security_triggers(&added, &[], &[]);
        assert_eq!(hits.len(), 3, "all three new shapes fire: {hits:?}");
        // Whole-text twin (pre-push file scan): context lines count too.
        let pat = format!(
            "github_pat_{}",
            "11ABCDEFGHIJKLMN0aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789abcd"
        );
        let text = format!("token: {pat}\nclean line\n");
        assert_eq!(secret_patterns_in_text(&text).len(), 1);
        assert!(secret_patterns_in_text("nothing secret here\n").is_empty());
        // Word-boundary regression (PR #34 review): `sk-` inside an
        // ordinary hyphenated word is not a key.
        assert!(
            secret_patterns_in_text("risk-assessment-tooling and ask-for-help-with-this\n")
                .is_empty(),
            "hyphenated prose must not match sk-"
        );
    }

    #[test]
    fn crate_sources_carry_no_pattern_shaped_literals() {
        // PR #34 review guard: the pre-push gate whole-file-scans every
        // touched file, so a full-length secret literal in test code
        // self-trips the gate on the very files security tasks must
        // edit. Fixtures build secrets dynamically (format!/repeat/
        // concat splits); this test keeps every crate source clean.
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates dir")
            .parent()
            .expect("workspace root")
            .join("crates");
        let mut files = Vec::new();
        walk(&root, &mut files);
        assert!(
            !files.is_empty(),
            "walk found no crate sources under {root:?}"
        );
        let mut offenders = Vec::new();
        for f in &files {
            let text = std::fs::read_to_string(f).unwrap_or_default();
            if !secret_patterns_in_text(&text).is_empty() {
                offenders.push(f.display().to_string());
            }
        }
        assert!(
            offenders.is_empty(),
            "pattern-shaped literals in sources (build fixtures dynamically): {offenders:?}"
        );
    }

    #[test]
    fn protected_path_uses_scope_drift_semantics() {
        let hits = security_triggers(
            "",
            &s(&[".github/workflows/ci.yml"]),
            &s(&[".github/workflows/**"]),
        );
        assert_eq!(
            hits,
            vec![SecurityTrigger::ProtectedPath(
                ".github/workflows/ci.yml".into()
            )]
        );
        let miss = security_triggers("", &s(&["src/lib.rs"]), &s(&[".github/workflows/**"]));
        assert!(
            miss.is_empty(),
            "path outside protected patterns must not fire"
        );
    }

    #[test]
    fn auth_crypto_segment_match_is_case_insensitive_whole_segment() {
        let hits = security_triggers("", &s(&["backend/src/auth/session.rs"]), &[]);
        assert_eq!(
            hits,
            vec![SecurityTrigger::AuthCryptoPath(
                "backend/src/auth/session.rs".into()
            )]
        );
        let ci = security_triggers("", &s(&["Backend/SRC/Deploy/x.tf"]), &[]);
        assert_eq!(ci.len(), 1, "segment match is case-insensitive: {ci:?}");
        let near = security_triggers(
            "",
            &s(&["backend/src/sessions/manager.rs", "auth_notes.md"]),
            &[],
        );
        assert!(near.is_empty(), "whole-segment match only: {near:?}");
    }

    #[test]
    fn readiness_constructor_mirrors_the_truth_table() {
        let all = readiness("abc".into(), true, true, true, 0, 0);
        assert!(all.ready());
        assert!(!readiness("abc".into(), false, true, true, 0, 0).ready());
        assert!(!readiness("abc".into(), true, false, true, 0, 0).ready());
        assert!(!readiness("abc".into(), true, true, false, 0, 0).ready());
        assert!(!readiness("abc".into(), true, true, true, 1, 0).ready());
        assert!(!readiness("abc".into(), true, true, true, 0, 1).ready());
    }

    #[test]
    fn undeclared_protected_touches_fire_without_decl() {
        // 11A §3: a protected touch INSIDE the plan's declared scope still
        // fires when the approved version never declared the protected
        // pattern; the decl, not the scope, is the judge.
        let touched = s(&["src/main.rs", "Makefile", "deploy/run.sh"]);
        let protected = s(&["Makefile", "deploy/**"]);
        assert_eq!(
            undeclared_protected(&touched, &protected, &[]),
            s(&["Makefile", "deploy/run.sh"]),
            "touched order preserved; unprotected paths never listed"
        );
    }

    #[test]
    fn matched_patterns_are_the_ci_declaration_payload() {
        // Finding 6: the CI judge declares against registry PATTERNS, not
        // touched paths. The payload must be the patterns themselves, in
        // registry order, deduped, hitting with the same matcher the gate
        // uses (`deploy/**` covers `deploy/docker-compose.yml`; the path
        // does not contain the pattern).
        let protected = s(&["Makefile", "deploy/**", ".github/workflows/**"]);
        let touched = s(&["deploy/docker-compose.yml", "src/main.rs", "Makefile"]);
        assert_eq!(
            matched_protected_patterns(&touched, &protected),
            s(&["Makefile", "deploy/**"]),
            "registry order; untouched patterns never listed"
        );
        // Two paths under one pattern yield the pattern once.
        assert_eq!(
            matched_protected_patterns(&s(&["deploy/a.sh", "deploy/nested/b.sh"]), &protected),
            s(&["deploy/**"])
        );
        assert!(matched_protected_patterns(&s(&["README.md"]), &protected).is_empty());
    }

    #[test]
    fn declared_patterns_clear_the_gate() {
        let touched = s(&["Makefile", "deploy/run.sh"]);
        let protected = s(&["Makefile", "deploy/**"]);
        // Full decls: every protected touch is covered, the gate is clear.
        assert!(
            undeclared_protected(&touched, &protected, &s(&["Makefile", "deploy/**"])).is_empty()
        );
        // A DECL BROADER than the protected pattern still counts: `deploy/**`
        // declared against a protected `deploy/run.sh` covers it — decls are
        // judged by the same matcher, never by string equality.
        assert!(undeclared_protected(
            &s(&["deploy/run.sh"]),
            &s(&["deploy/run.sh"]),
            &s(&["deploy/**"])
        )
        .is_empty());
        // Partial decls leave exactly the undeclared remainder.
        assert_eq!(
            undeclared_protected(&touched, &protected, &s(&["Makefile"])),
            s(&["deploy/run.sh"])
        );
        assert_eq!(
            undeclared_protected(&touched, &protected, &s(&["deploy/run.sh"])),
            s(&["Makefile"])
        );
    }

    #[test]
    fn undeclared_protected_is_empty_on_empty_inputs_and_dedups() {
        assert!(undeclared_protected(&[], &s(&["Makefile"]), &[]).is_empty());
        assert!(undeclared_protected(&s(&["Makefile"]), &[], &[]).is_empty());
        // Repeated touches of the same protected path list once.
        assert_eq!(
            undeclared_protected(&s(&["Makefile", "Makefile"]), &s(&["Makefile"]), &[]),
            s(&["Makefile"])
        );
    }
}
