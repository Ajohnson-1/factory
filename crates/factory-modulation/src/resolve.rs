//! `(role, model)` → profile resolution.
//!
//! The caller supplies the role's *effective primary* — the head of
//! `RepoConfig::model_chain_for_role(role)`, or `None` when the role runs the
//! host default (no pinned primary). Resolution is first-match in the
//! registry's deterministic (file-name) order; a profile with several matches
//! is shadowed by the earlier one, so the owner controls precedence by file
//! order.
//!
//! Matching follows [`ProfileMatch`]: both `roles` and `models` are
//! "empty means any". A role with no pinned primary (`model == None`) never
//! matches a profile that declares specific `models` — the §9 audit's
//! structural-profiles recommendation is to leave `models` empty so a profile
//! covers the whole (single-model) fleet.

use crate::profile::{ModulationProfile, ProfileMatch};

/// The first profile whose `match` selects `(role, model)`, or `None`.
pub fn resolve<'a>(
    profiles: &'a [ModulationProfile],
    role: &str,
    model: Option<&str>,
) -> Option<&'a ModulationProfile> {
    profiles
        .iter()
        .find(|p| matches_role(&p.r#match, role) && matches_model(&p.r#match, model))
}

fn matches_role(m: &ProfileMatch, role: &str) -> bool {
    m.roles.is_empty() || m.roles.iter().any(|r| r == role)
}

fn matches_model(m: &ProfileMatch, model: Option<&str>) -> bool {
    // Empty `models` = any model, including an unpinned host-default role.
    if m.models.is_empty() {
        return true;
    }
    // A specific model list requires a pinned primary; the host default is
    // not knowable here, so it never matches a model-specific profile.
    let Some(model) = model else {
        return false;
    };
    m.models.iter().any(|glob| {
        wildcard_match(
            &glob.chars().collect::<Vec<_>>(),
            &model.chars().collect::<Vec<_>>(),
        )
    })
}

/// `*`-wildcard match over char slices (`*` = any run of characters,
/// including empty). No other metacharacters: a profile glob is a prefix/
/// substring pattern over a model id, not a regex (the plan's "no user
/// regexes" rule).
fn wildcard_match(pattern: &[char], text: &[char]) -> bool {
    let mut p = 0usize;
    let mut t = 0usize;
    let mut star_p: Option<usize> = None;
    let mut star_t = 0usize;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star_p = Some(p);
            star_t = t;
            p += 1;
        } else if let Some(sp) = star_p {
            // Backtrack: let the most recent `*` swallow one more char.
            p = sp + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    // Whatever pattern remains must be all `*`.
    pattern[p..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::PROFILE_SCHEMA;

    fn profile(id: &str, roles: &[&str], models: &[&str]) -> ModulationProfile {
        serde_json::from_value(serde_json::json!({
            "schema": PROFILE_SCHEMA,
            "profile_id": id,
            "version": 1,
            "match": { "roles": roles, "models": models },
            "provenance": { "source": "test" }
        }))
        .expect("test profile builds")
    }

    #[test]
    fn role_list_selects_only_listed_roles() {
        let ps = vec![profile("p", &["implementer"], &[])];
        assert!(resolve(&ps, "implementer", None).is_some());
        assert!(resolve(&ps, "planner", None).is_none());
        assert!(resolve(&ps, "security", None).is_none());
    }

    #[test]
    fn empty_roles_matches_every_role() {
        let ps = vec![profile("p", &[], &[])];
        for role in [
            "planner",
            "implementer",
            "correctness",
            "security",
            "maintainability",
        ] {
            assert!(resolve(&ps, role, None).is_some(), "{role} should match");
        }
    }

    #[test]
    fn model_glob_matches_pinned_primary() {
        let ps = vec![profile("p", &[], &["Qwen4*"])];
        assert!(resolve(&ps, "implementer", Some("Qwen4-35B-A3B-8bit")).is_some());
        assert!(resolve(&ps, "implementer", Some("Qwen4")).is_some());
        assert!(resolve(&ps, "implementer", Some("gpt-5.2")).is_none());
    }

    #[test]
    fn unpinned_role_never_matches_a_model_specific_profile() {
        // The host default is not knowable to the resolver; a profile that
        // declares specific models must not claim an unpinned role.
        let ps = vec![profile("p", &[], &["Qwen4*"])];
        assert!(resolve(&ps, "implementer", None).is_none());
    }

    #[test]
    fn empty_models_matches_any_model_including_unpinned() {
        let ps = vec![profile("p", &[], &[])];
        assert!(resolve(&ps, "implementer", None).is_some());
        assert!(resolve(&ps, "implementer", Some("anything")).is_some());
    }

    #[test]
    fn first_match_wins_in_registry_order() {
        // Two profiles both matching; the earlier (file order) wins.
        let ps = vec![
            profile("first", &["implementer"], &[]),
            profile("second", &["implementer"], &[]),
        ];
        assert_eq!(
            resolve(&ps, "implementer", None).map(|p| p.profile_id.as_str()),
            Some("first")
        );
    }

    #[test]
    fn no_match_returns_none() {
        let ps = vec![profile("p", &["security"], &["gpt*"])];
        assert!(resolve(&ps, "implementer", Some("Qwen4")).is_none());
        assert!(resolve(&ps, "security", Some("gpt-5")).is_some());
    }

    #[test]
    fn wildcard_match_basics() {
        let m = |pat: &str, txt: &str| {
            wildcard_match(
                &pat.chars().collect::<Vec<_>>(),
                &txt.chars().collect::<Vec<_>>(),
            )
        };
        assert!(m("*", ""));
        assert!(m("*", "anything"));
        assert!(m("Qwen4*", "Qwen4-35B-A3B-8bit"));
        assert!(m("*-35B*", "Qwen4-35B-A3B"));
        assert!(m("exact", "exact"));
        assert!(!m("exact", "exacts"));
        assert!(!m("Qwen4*", "gpt-5"));
        assert!(!m("a*b", "axxa")); // trailing b missing
        assert!(m("a*b", "ab")); // * matches empty
        assert!(m("a*b", "axxb"));
        assert!(!m("a*b*", "ba")); // leading a missing
    }
}
