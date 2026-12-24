//! Render a profile's role-matched sections into a spawn-message block under
//! a hard token cap.
//!
//! The cap is the plan's `composition.max_turn0_tokens` discipline: the
//! rendered block never exceeds the ceiling, because a section that does not
//! fit is **dropped whole**, never truncated. A half-injected policy section
//! is worse than none (it can assert a contract the agent then cannot see
//! the rest of), so sections are atomic.
//!
//! Sections are considered in declaration order; one that does not fit is
//! skipped and later ones are still considered, so the budget is used fully
//! without ever reordering what the owner wrote first. The renderer emits the
//! section bodies joined by a blank line; wrapping the block in a prompt
//! header is the orchestrator's concern (P1b), not this crate's.
//!
//! # Token estimate
//!
//! [`estimate_tokens`] is the standard `chars / 4` heuristic (ceiling, min 1
//! for non-empty text). It is an approximation — a real BPE tokenizer may
//! differ by ~20% on prose — and the cap is a context-budget guardrail, not a
//! billing figure. The join separator (a blank line between sections) is not
//! counted; at a few sections it is negligible against a 350-token ceiling.

use crate::profile::ModulationProfile;

/// The default block ceiling: pi-modulator's `composition.max_turn0_tokens`
/// (~350), per P1 of the plan. A profile section may lower its own ceiling
/// (`Section::max_tokens`) but the render-level cap is the outer bound.
pub const DEFAULT_SECTION_TOKEN_CAP: u32 = 350;

/// Why a section was not emitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropReason {
    /// The section's own estimate exceeds its `max_tokens` ceiling.
    OverSectionCap,
    /// The section would push the block past the remaining render budget.
    OverRemainingBudget,
}

/// The result of a render: the block text plus what was included and dropped,
/// so a shadow record (or an operator reading a trace) can see exactly what
/// the cap did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedBlock {
    /// The rendered section bodies, joined by a blank line. Empty if nothing
    /// fit. The caller wraps this in the prompt header.
    pub text: String,
    /// Ids of the sections emitted, in declaration order.
    pub included: Vec<String>,
    /// `(id, reason)` for each role-matched section the cap dropped.
    pub dropped: Vec<(String, DropReason)>,
    /// The summed estimate of the included sections (the separators are not
    /// counted — see the module docs).
    pub estimated_tokens: u32,
    /// The render-level cap that was applied.
    pub cap: u32,
}

impl RenderedBlock {
    /// True when no section was emitted (nothing matched, or nothing fit).
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

/// `chars / 4` ceiling, min 1 for non-empty text, 0 for empty. See the module
/// docs for the approximation caveat.
pub fn estimate_tokens(text: &str) -> u32 {
    let chars = text.chars().count();
    if chars == 0 {
        return 0;
    }
    // chars/4 rounded up; never 0 for non-empty text.
    chars.div_ceil(4) as u32
}

/// Render `profile`'s sections that apply to `role`, under `cap` (or
/// [`DEFAULT_SECTION_TOKEN_CAP`]). Sections whose `roles` list is non-empty
/// and does not contain `role` are skipped silently (they were never this
/// role's to inject); only role-matched sections that the cap excludes appear
/// in `dropped`.
pub fn render(profile: &ModulationProfile, role: &str, cap: Option<u32>) -> RenderedBlock {
    let cap = cap.unwrap_or(DEFAULT_SECTION_TOKEN_CAP);
    let mut parts: Vec<&str> = Vec::new();
    let mut included = Vec::new();
    let mut dropped = Vec::new();
    let mut used: u32 = 0;

    for section in &profile.sections {
        // Role filter: a section with an explicit role list only applies to
        // those roles. Skipping is not "dropping by cap" — it never belonged
        // to this role.
        if !section.roles.is_empty() && !section.roles.iter().any(|r| r == role) {
            continue;
        }
        let est = estimate_tokens(&section.text);
        let section_cap = section.max_tokens.unwrap_or(u32::MAX);
        if est > section_cap {
            dropped.push((section.id.clone(), DropReason::OverSectionCap));
            continue;
        }
        if used.saturating_add(est) > cap {
            dropped.push((section.id.clone(), DropReason::OverRemainingBudget));
            continue;
        }
        used += est;
        parts.push(section.text.as_str());
        included.push(section.id.clone());
    }

    RenderedBlock {
        text: parts.join("\n\n"),
        included,
        dropped,
        estimated_tokens: used,
        cap,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{Section, PROFILE_SCHEMA};

    fn section(id: &str, roles: &[&str], max_tokens: Option<u32>, text: &str) -> Section {
        Section {
            id: id.into(),
            roles: roles.iter().map(|s| s.to_string()).collect(),
            max_tokens,
            text: text.into(),
        }
    }

    fn profile(sections: Vec<Section>) -> ModulationProfile {
        serde_json::from_value(serde_json::json!({
            "schema": PROFILE_SCHEMA,
            "profile_id": "p",
            "version": 1,
            "match": {},
            "sections": sections,
            "provenance": { "source": "test" }
        }))
        .expect("test profile builds")
    }

    #[test]
    fn estimate_tokens_basics() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("a"), 1); // min 1 for non-empty
        assert_eq!(estimate_tokens("hello"), 2); // ceil(5/4)
        assert_eq!(estimate_tokens("hello!!"), 2); // ceil(7/4)
                                                   // Monotonic in length.
        assert!(estimate_tokens("aaaa") < estimate_tokens("aaaaaaaaaa"));
    }

    #[test]
    fn renders_role_matched_sections_in_order() {
        let p = profile(vec![
            section("a", &[], None, "first contract"),
            section("b", &["implementer"], None, "second contract"),
        ]);
        let r = render(&p, "implementer", None);
        assert_eq!(r.included, vec!["a", "b"]);
        assert!(r.dropped.is_empty());
        assert_eq!(r.text, "first contract\n\nsecond contract");
        assert!(!r.is_empty());
    }

    #[test]
    fn role_mismatched_sections_are_skipped_not_dropped() {
        let p = profile(vec![section("impl-only", &["implementer"], None, "x")]);
        let r = render(&p, "security", None);
        assert!(r.is_empty());
        assert!(r.included.is_empty());
        // A section that was never this role's is not a cap drop.
        assert!(r.dropped.is_empty());
    }

    #[test]
    fn section_over_its_own_cap_is_dropped() {
        // 40 chars = 10 tokens; cap 5 => dropped for exceeding the section cap.
        let p = profile(vec![section("big", &[], Some(5), &"a".repeat(40))]);
        let r = render(&p, "implementer", None);
        assert!(r.is_empty());
        assert_eq!(
            r.dropped,
            vec![("big".to_string(), DropReason::OverSectionCap)]
        );
    }

    #[test]
    fn section_over_remaining_budget_is_dropped() {
        // Two 100-token sections (400 chars each), render cap 150: the first
        // fits (100 <= 150), the second does not (100+100 > 150).
        let text = "a".repeat(400);
        let p = profile(vec![
            section("one", &[], None, &text),
            section("two", &[], None, &text),
        ]);
        let r = render(&p, "implementer", Some(150));
        assert_eq!(r.included, vec!["one"]);
        assert_eq!(
            r.dropped,
            vec![("two".to_string(), DropReason::OverRemainingBudget)]
        );
        assert_eq!(r.estimated_tokens, 100);
        assert!(r.estimated_tokens <= r.cap);
    }

    #[test]
    fn later_smaller_section_still_fits_after_a_drop() {
        // Declaration order [big, small]; big does not fit the 150 budget,
        // small does. Greedy-skip uses the budget without reordering.
        let p = profile(vec![
            section("big", &[], None, &"a".repeat(400)), // 100 tokens
            section("small", &[], None, &"b".repeat(40)), // 10 tokens
        ]);
        // Cap 50: big (100) exceeds it outright; small (10) fits.
        let r = render(&p, "implementer", Some(50));
        assert_eq!(r.included, vec!["small"]);
        assert_eq!(
            r.dropped,
            vec![("big".to_string(), DropReason::OverRemainingBudget)]
        );
    }

    #[test]
    fn rendered_block_never_exceeds_the_cap() {
        let p = profile(vec![
            section("a", &[], None, &"a".repeat(200)),
            section("b", &[], None, &"b".repeat(200)),
            section("c", &[], None, &"c".repeat(200)),
        ]);
        let r = render(&p, "implementer", Some(100));
        assert!(r.estimated_tokens <= 100);
        // 50 tokens each: only "a" fits (50 <= 100), "b" would make 100 (fits
        // exactly), "c" would make 150 (> 100).
        assert_eq!(r.included, vec!["a", "b"]);
    }

    #[test]
    fn default_cap_is_applied_when_none_given() {
        let p = profile(vec![section("a", &[], None, &"a".repeat(40))]);
        let r = render(&p, "implementer", None);
        assert_eq!(r.cap, DEFAULT_SECTION_TOKEN_CAP);
    }

    #[test]
    fn dropped_section_text_never_appears_in_output() {
        // Atomicity: a dropped section's body must not leak into the block.
        let marker = "SECRET-POLICY-TEXT";
        let p = profile(vec![section(
            "over",
            &[],
            Some(1),
            &format!("{marker} {}", "a".repeat(40)),
        )]);
        let r = render(&p, "implementer", None);
        assert!(!r.text.contains(marker));
        assert!(r.is_empty());
    }
}
