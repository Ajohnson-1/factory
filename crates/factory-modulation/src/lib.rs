//! `factory-modulation` — the factory's behavioral-policy mechanism (P1 of
//! `plans/pi-modulator-modulation-plan-2026-12-23.md`).
//!
//! A *profile* is pinned, schema-validated JSON that carries behavioral
//! policy as data: which roles/models it matches, a calibration record, a
//! set of bounded prompt `sections`, and (P2) gate declarations. This crate
//! does exactly four things, all pure and deterministic:
//!
//! 1. **load** + validate + SHA-256 pin-check a directory of profiles
//!    ([`loader::load`]);
//! 2. **resolve** `(role, model)` to a profile ([`resolve::resolve`]);
//! 3. **render** a profile's matched sections into a spawn-message block
//!    under a hard token cap ([`render::render`]);
//! 4. carry the [`ModulationProfile`] schema the registry pins against.
//!
//! It never launches, never injects, never reads the event log. Whether a
//! resolved profile is injected, shadow-recorded, or ignored is the
//! orchestrator's decision (`[repos.modulation]` in `config/repos.toml`);
//! the crate's contract is that a load failure is a hard failure (a profile
//! that fails its pin or schema is never silently trusted) and that a render
//! never exceeds its token cap.
//!
//! # Doctrine
//!
//! - Policy is data, not code: profiles are inert JSON validated against a
//!   strict schema (`deny_unknown_fields`); there is no JS, no shell, no
//!   user regexes.
//! - Pinning is mechanical: every profile file must match its recorded
//!   SHA-256 in `lock.toml`, or the load fails. Absence of a pin is a
//!   failure, never a trust-by-omission.
//! - Structural over model-specific: the §9 audit found model-specific
//!   review rules do not beat a shared structural default, so profiles carry
//!   structural contracts, and `match.models` is usually empty (= any model).

pub mod loader;
pub mod profile;
pub mod render;
pub mod resolve;

pub use loader::{load, sha256_hex, LoadError, Lock};
pub use profile::{
    Calibration, GateDeclaration, ModulationProfile, ProfileMatch, Provenance, Section,
    PROFILE_SCHEMA,
};
pub use render::{estimate_tokens, render, DropReason, RenderedBlock, DEFAULT_SECTION_TOKEN_CAP};
pub use resolve::resolve;

/// The wire schema identifier every profile must carry. A profile whose
/// `schema` field differs is a load failure — the schema evolves by bumping
/// this constant and migrating profiles, never by silent drift.
///
/// Re-exported from [`profile`] for convenience.
pub const SCHEMA_V1: &str = PROFILE_SCHEMA;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_constant_is_stable() {
        // The schema id is a wire contract: renaming it orphans every pinned
        // profile. Pin the literal.
        assert_eq!(PROFILE_SCHEMA, "factory-modulation-profile/v1");
        assert_eq!(SCHEMA_V1, PROFILE_SCHEMA);
    }

    #[test]
    fn default_section_token_cap_matches_plan() {
        // P1 of the plan sets pi-modulator's `composition.max_turn0_tokens`
        // (~350) as the default ceiling. Pin the constant so a tweak is a
        // deliberate, reviewed change.
        assert_eq!(DEFAULT_SECTION_TOKEN_CAP, 350);
    }

    #[test]
    fn committed_seed_tree_loads_resolves_and_renders() {
        // End-to-end against the REAL committed `modulation/` tree: the seed
        // profile + lock.toml must be consistent, the profile must parse,
        // resolve for the fleet's roles, and render under the cap. This is
        // the contract the P1b orchestrator wiring relies on, and it fails
        // loudly if a profile edit forgets to re-pin.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../modulation");
        let profiles = load(&dir).expect("committed modulation tree loads (is the lock in sync?)");
        assert_eq!(
            profiles.len(),
            1,
            "the seed tree carries exactly one profile"
        );
        let seed = &profiles[0];
        assert_eq!(seed.profile_id, "factory-structural-v1");

        // The fleet's model (host default, unpinned) resolves: match.models
        // is empty = any model, so the structural profile covers the fleet.
        let matched = resolve(&profiles, "implementer", Some("Qwen4-35B-A3B-8bit"))
            .expect("implementer resolves");
        assert_eq!(matched.profile_id, "factory-structural-v1");

        // Implementer render carries the evidence contract, not the seam audit.
        let impl_block = render(seed, "implementer", None);
        assert!(impl_block
            .included
            .contains(&"evidence-contract".to_string()));
        assert!(!impl_block.included.contains(&"seam-audit".to_string()));
        assert!(impl_block.estimated_tokens <= impl_block.cap);

        // A reviewer role carries the seam audit, not the evidence contract.
        let rev_block = render(seed, "security", None);
        assert!(rev_block.included.contains(&"seam-audit".to_string()));
        assert!(!rev_block
            .included
            .contains(&"evidence-contract".to_string()));
        assert!(rev_block.estimated_tokens <= rev_block.cap);

        // Planner is outside match.roles: it resolves to nothing.
        assert!(resolve(&profiles, "planner", Some("Qwen4-35B-A3B-8bit")).is_none());
    }
}
