use serde::{Deserialize, Serialize};

/// Risk tier (v0 §9). The planner assigns one; a reviewer may RAISE it; only a
/// human may lower it. Enforced in code, not prompt: see docs/specs/8A.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RiskTier {
    /// Easily reversible: copy, styling, docs, tests.
    Tier1,
    /// Normal: features, refactors.
    Tier2,
    /// Hard to reverse: schema/migrations, auth, payments, infra/CI, data
    /// deletion, protected paths.
    Tier3,
}
