//! The `factory-modulation-profile/v1` wire schema.
//!
//! Every type is strict (`deny_unknown_fields`): an invented key is a load
//! failure, never a silently dropped field — the same doctrine the registry
//! applies to `config/repos.toml`. Profiles are inert data; nothing here is
//! executable.

use serde::{Deserialize, Serialize};

/// The wire schema identifier. See [`crate::SCHEMA_V1`].
pub const PROFILE_SCHEMA: &str = "factory-modulation-profile/v1";

/// One modulation profile: the pinned, validated unit of behavioral policy.
///
/// A profile matches a set of `(role, model)` pairs, carries a calibration
/// record (data a P2 gate or a human reads, never injected as a guard), a
/// list of bounded prompt `sections` (the structural contracts P1 injects),
/// and P2 `gates` (declared and pinned here, enforced never in P1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModulationProfile {
    /// Wire schema id; must equal [`PROFILE_SCHEMA`]. Validated at load.
    pub schema: String,
    /// Stable identity within a registry; the lock keys on it and the
    /// resolver reports it. Unique across the loaded set.
    pub profile_id: String,
    /// The profile's own revision. Bumped by a human when the content
    /// changes (which also changes its SHA-256 pin); informational to the
    /// loader, which trusts the pin, not the number.
    pub version: u32,
    /// Which `(role, model)` pairs this profile applies to.
    pub r#match: ProfileMatch,
    /// The model's review-tendency record. Data, not prose modulation: a P2
    /// gate or a human calibration reads it; P1 never injects it.
    #[serde(default)]
    pub calibration: Option<Calibration>,
    /// Bounded prompt sections, in declaration order. The renderer emits the
    /// role-matched ones under a hard token cap, dropping (never truncating)
    /// any section that does not fit.
    #[serde(default)]
    pub sections: Vec<Section>,
    /// P2 verdict/completion gate declarations. P1 parses, pins, and carries
    /// them; enforcement is P2. The shape here is deliberately minimal —
    /// P2 extends it (with a pin refresh) when it lands.
    #[serde(default)]
    pub gates: Vec<GateDeclaration>,
    /// Where this profile came from. Informational; never executed.
    pub provenance: Provenance,
}

/// The `(role, model)` selector. Both lists are "empty means any":
///
/// - `roles` empty ⇒ the profile applies to every role; otherwise it applies
///   only to the listed `AgentRole::from_name` wire names.
/// - `models` empty ⇒ the profile applies to every model (including an
///   unpinned host-default role); otherwise the role's effective primary must
///   match one of the `*`-globs. A role with no pinned primary (`None`) never
///   matches a non-empty `models` list.
///
/// The §9 audit found structural policy transfers across models while
/// model-specific prose does not, so the common case is `models = []`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileMatch {
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub models: Vec<String>,
}

/// The model's review-tendency record — first-class data (the plan's
/// "calibration" field). Free text a P2 gate interpolates into a refusal or
/// a human reads during calibration; P1 never injects it into a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Calibration {
    /// The standing review-tendency note (e.g. an over-approval signature).
    #[serde(default)]
    pub review_tendency: Option<String>,
    /// The deviation record a gate checks against (pi-modulator's
    /// `ownRecord(over-pass)` analogue): what this model tends to get wrong
    /// in review, as data.
    #[serde(default)]
    pub review_dev_record: Option<String>,
}

/// One bounded prompt section: a structural contract rendered into the
/// spawn-message block. Sections are atomic — the renderer includes a section
/// whole or drops it whole, never truncating mid-text (a half-injected policy
/// is worse than none).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    /// Stable identity within the profile; the render report names dropped
    /// sections by id.
    pub id: String,
    /// Roles this section applies to (a subset of the profile's `match.roles`
    /// in spirit); empty ⇒ every role the profile matched.
    #[serde(default)]
    pub roles: Vec<String>,
    /// Per-section token ceiling. `None` ⇒ the render-level cap applies to
    /// this section alone. The renderer drops a section whose estimated size
    /// exceeds the smaller of the two.
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// The section body. Interpolation of `{{var}}` placeholders is a P2
    /// concern; P1 renders the text verbatim.
    pub text: String,
}

/// A P2 gate declaration. P1 parses and pins these but does not interpret
/// them; `kind` is the P2 vocabulary (`escalate_demoted_finding`,
/// `verify_runtime_claim`, …) and `params` is carried verbatim for P2. The
/// lenient `params` map is the one deliberate exception to strictness: gate
/// params are P2's schema, and P1 must not have to guess it — but a gate is
/// still pinned by the profile's SHA-256, so it cannot change under P1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateDeclaration {
    /// Stable identity within the profile.
    pub id: String,
    /// The P2 gate kind. P1 does not validate the vocabulary.
    pub kind: String,
    /// Gate parameters, carried verbatim for P2. P1 never reads them.
    #[serde(default)]
    pub params: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Provenance: where the profile came from. Informational, never executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provenance {
    /// Human-readable origin (author + why).
    pub source: String,
    /// ISO-8601 date the profile was authored, informational.
    #[serde(default)]
    pub authored: Option<String>,
    /// Upstream research / records this profile draws on (plan files,
    /// reports). Informational.
    #[serde(default)]
    pub references: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_json() -> serde_json::Value {
        serde_json::json!({
            "schema": PROFILE_SCHEMA,
            "profile_id": "p",
            "version": 1,
            "match": { "roles": ["implementer"], "models": [] },
            "sections": [],
            "gates": [],
            "provenance": { "source": "test" }
        })
    }

    #[test]
    fn minimal_profile_roundtrips() {
        let v = minimal_json();
        let p: ModulationProfile = serde_json::from_value(v.clone()).expect("minimal parses");
        assert_eq!(p.profile_id, "p");
        assert_eq!(p.r#match.roles, vec!["implementer"]);
        assert!(p.calibration.is_none());
        assert!(p.sections.is_empty());
        // Re-serializing must preserve the wire shape (roundtrip stability).
        let back = serde_json::to_value(&p).expect("serializes");
        assert_eq!(back["profile_id"], v["profile_id"]);
        assert_eq!(back["match"]["roles"], v["match"]["roles"]);
    }

    #[test]
    fn invented_top_level_key_fails() {
        // Strictness: a typo'd or invented key is a load failure, never a
        // dropped field (the registry doctrine, applied to profiles).
        let mut v = minimal_json();
        v["colour"] = serde_json::json!("red");
        let err = serde_json::from_value::<ModulationProfile>(v).unwrap_err();
        assert!(
            err.to_string().contains("colour"),
            "error should name the offending key: {err}"
        );
    }

    #[test]
    fn invented_nested_key_fails() {
        let mut v = minimal_json();
        v["provenance"]["origin"] = serde_json::json!("x");
        assert!(serde_json::from_value::<ModulationProfile>(v).is_err());
    }

    #[test]
    fn gates_carry_verbatim_params() {
        // P1 must not choke on (or drop) a P2-shaped gate: params ride
        // verbatim so P2 can extend the shape without re-pinning around P1.
        let mut v = minimal_json();
        v["gates"] = serde_json::json!([
            { "id": "g1", "kind": "escalate_demoted_finding", "params": { "max_blocking": 3 } }
        ]);
        let p: ModulationProfile = serde_json::from_value(v).expect("gate parses");
        assert_eq!(p.gates.len(), 1);
        assert_eq!(p.gates[0].kind, "escalate_demoted_finding");
        assert_eq!(p.gates[0].params["max_blocking"], serde_json::json!(3));
    }

    #[test]
    fn match_defaults_to_empty_lists() {
        // `match` with no keys = match everything (both lists empty).
        let v = serde_json::json!({
            "schema": PROFILE_SCHEMA,
            "profile_id": "p",
            "version": 1,
            "match": {},
            "provenance": { "source": "t" }
        });
        let p: ModulationProfile = serde_json::from_value(v).expect("empty match parses");
        assert!(p.r#match.roles.is_empty());
        assert!(p.r#match.models.is_empty());
    }
}
