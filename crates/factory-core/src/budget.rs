//! Per-tier budgets (v0 §8 + review P1: caps beyond tokens). Exhaustion must
//! never prevent reporting/escalation: `CLEANUP_RESERVE` is spent only on
//! summary, cleanup, and escalation work.
//!
//! 2026-12-09 (owner directive): the caps no longer ENFORCE — the
//! orchestrator's `budget_exhausted` gate is disabled and usage is tracked
//! as a metric only. The numbers below remain the restore point and the
//! gh-token TTL source (`wall_clock_secs`).
//!
//! The LIVE spend enforcement is the results gate beside the dormant caps:
//! [`large_spend_tokens`] turns the tier's token cap into the LARGE-SPEND
//! threshold, and the orchestrator's `spend_gate` requires a result (an open
//! PR) once spend crosses it (12A §10, gap P1.2) — the talk's prescription:
//! require results for large spend rather than cap.

use crate::tier::RiskTier;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    pub tokens: u64,
    pub wall_clock_secs: u64,
    pub agent_invocations: u64,
    pub tool_calls: u64,
    pub ci_reruns: u64,
    pub pr_updates: u64,
    pub review_rounds: u32,
    pub dollars_cents: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub tokens: u64,
    pub wall_clock_secs: u64,
    /// Sum of per-run wall-clock (`agent_runs.duration_secs`, recorded at
    /// finish) over the task's runs — distinct from `wall_clock_secs`,
    /// which is TASK age (created → now). Metric only (G12): never
    /// consulted by [`Usage::first_exhausted`].
    pub run_wall_clock_secs: u64,
    pub agent_invocations: u64,
    pub tool_calls: u64,
    pub ci_reruns: u64,
    pub pr_updates: u64,
    pub review_rounds: u32,
    pub dollars_cents: u64,
}

impl Usage {
    /// Name of the first exhausted budget, if any. The orchestrator turns
    /// that into a `BudgetExhausted { budget }` event.
    pub fn first_exhausted(&self, b: &Budget) -> Option<&'static str> {
        if self.tokens >= b.tokens {
            return Some("tokens");
        }
        if self.wall_clock_secs >= b.wall_clock_secs {
            return Some("wall_clock");
        }
        if self.agent_invocations >= b.agent_invocations {
            return Some("agent_invocations");
        }
        if self.tool_calls >= b.tool_calls {
            return Some("tool_calls");
        }
        if self.ci_reruns >= b.ci_reruns {
            return Some("ci_reruns");
        }
        if self.pr_updates >= b.pr_updates {
            return Some("pr_updates");
        }
        if self.review_rounds >= b.review_rounds {
            return Some("review_rounds");
        }
        if self.dollars_cents >= b.dollars_cents {
            return Some("dollars");
        }
        None
    }
}

/// Conservative starting caps (review decision 6: start tight, tune with the
/// first 20 tasks' actual data). First tuning, live tasks (2026-11-30): a
/// docs-only tier-1 README task burned 541K tokens across the planner run and
/// two interrupted implementer attempts, and its whole life — plan, approval,
/// crash, recovery, checks — ran past 3 h of age (`wall_clock` is task age, so
/// a crash-and-resume cycle plus one human turnaround blows any cap that only
/// fits a clean run). The caps now fit a clean run plus two crash-recoveries;
/// everything else keeps the original shape until the next data says otherwise.
///
/// Second tuning (2026-12-03, M5 exit run): the same docs-only Tier-1 shape
/// (README deploy section, 21 turns, 25 tool calls — no loop) cost a SINGLE
/// implementer run 1,187,716 tokens against the 1M cap. The local endpoint
/// re-sends the whole context every turn, so per-task token cost scales with
/// turns×context, not with work done; the old numbers, calibrated on
/// interrupted attempts of an earlier model/config mix, strangled one clean
/// docs run — and once spent they starved the review dispatch behind them
/// too. The token caps tripled (Tier 1 → 3M, keeping the 1:2:4 tier ratio);
/// every other budget dimension — invocations, tool calls, CI reruns, PR
/// updates, review rounds, wall clock — is untouched, because those measured
/// behavior, not transport overhead. Planner runs ARE counted: since
/// 7b0fc69 (2026-12-11) `planner_once` books every planner run into
/// `agent_runs` (role "planner", container-side via `planner_launch`), so
/// `usage`, `token_breakdown`, `overhead_stats`, and the laya export all
/// include planner tokens — the historical "CLI-side, uncounted" accounting
/// gap this comment once claimed is closed, and planner tokens count toward
/// the results gate ([`large_spend_tokens`] below).
pub fn default_budgets() -> (Budget, Budget, Budget) {
    let review_rounds = crate::state::MAX_REVIEW_ROUNDS;
    (
        Budget {
            // Second recalibration same day (M5 exit run, 04:20 UTC): a
            // crash-light docs round-trip — planner + implementer + one
            // fix batch + push + PR — measured 3,814,788 tokens, so the
            // 3M cap tripped the review-dispatch gate with a live PR #4
            // already open. The tripling below was sized for
            // implementer+fixes only; review rounds re-send the diff
            // twice per round (correctness+security, Tier-1 truncated),
            // so the caps move to 5/10/20M — still one order below any
            // cloud-API bill, still the launch gate's only teeth.
            tokens: 5_000_000,
            wall_clock_secs: 14_400,
            // 6 -> 8 -> 12 (M5 exit run): reviewer dispatch is a launch
            // too, gated on this same dimension. The exit run's
            // disk-crash loop alone burned 7 invocations before PR #4,
            // and a clean round-trip is 1 planner + 1 implementer + 2
            // fix batches + up to 3 review rounds x 2 reviewers +
            // redispatch slack = ~12. Sized for the whole lifecycle;
            // the per-run attempt-streak bound (5) still catches spin
            // loops long before this cap.
            agent_invocations: 12,
            tool_calls: 400,
            ci_reruns: 3,
            pr_updates: 5,
            review_rounds,
            dollars_cents: 1_500,
        },
        Budget {
            tokens: 10_000_000,
            wall_clock_secs: 28_800,
            // 16 -> 24: same reviewer-dispatch reasoning as Tier 1.
            agent_invocations: 24,
            tool_calls: 2_000,
            ci_reruns: 5,
            pr_updates: 10,
            review_rounds,
            dollars_cents: 6_000,
        },
        Budget {
            tokens: 20_000_000,
            wall_clock_secs: 57_600,
            // 28 -> 36: same reviewer-dispatch reasoning as Tier 1.
            agent_invocations: 36,
            tool_calls: 4_000,
            ci_reruns: 5,
            pr_updates: 15,
            review_rounds,
            dollars_cents: 15_000,
        },
    )
}

/// The results-gate threshold for a tier: the tier's own token cap from
/// [`default_budgets`]. The numbers keep their data-tuned calibration; only
/// the SEMANTICS changed — 2026-12-09 disabled the caps as stop signs
/// (owner directive), and this function is the restore point's other use:
/// spend at or above it REQUIRES a result (an open PR) before the next
/// implementer dispatch (`flow::spend_gate`, 12A §10), rather than stopping.
pub fn large_spend_tokens(tier: RiskTier) -> u64 {
    let (tier1, tier2, tier3) = default_budgets();
    match tier {
        RiskTier::Tier1 => tier1.tokens,
        RiskTier::Tier2 => tier2.tokens,
        RiskTier::Tier3 => tier3.tokens,
    }
}

/// Small operational budget always reserved on top of the task budget, spent
/// only to preserve state, redact, and escalate on exhaustion.
pub const CLEANUP_RESERVE_CENTS: u64 = 100;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_cap_is_detected_independently() {
        let (b1, _, _) = default_budgets();
        let base = Usage {
            tokens: 1,
            wall_clock_secs: 0,
            run_wall_clock_secs: 0,
            agent_invocations: 0,
            tool_calls: 0,
            ci_reruns: 0,
            pr_updates: 0,
            review_rounds: 0,
            dollars_cents: 0,
        };
        assert_eq!(base.first_exhausted(&b1), None);

        let mut u = base;
        u.ci_reruns = b1.ci_reruns;
        assert_eq!(u.first_exhausted(&b1), Some("ci_reruns"));

        let mut u = base;
        u.dollars_cents = b1.dollars_cents;
        assert_eq!(u.first_exhausted(&b1), Some("dollars"));
    }

    #[test]
    fn large_spend_tokens_matches_the_tier_token_caps() {
        // The results gate (12A §10) rides the tier's token cap: the
        // data-tuned numbers are the numbers — one source for the
        // dormant restore point and the live large-spend threshold.
        let (b1, b2, b3) = default_budgets();
        assert_eq!(large_spend_tokens(RiskTier::Tier1), b1.tokens);
        assert_eq!(large_spend_tokens(RiskTier::Tier2), b2.tokens);
        assert_eq!(large_spend_tokens(RiskTier::Tier3), b3.tokens);
        assert_eq!(b1.tokens, 5_000_000);
        assert_eq!(b2.tokens, 10_000_000);
        assert_eq!(b3.tokens, 20_000_000);
    }
}
