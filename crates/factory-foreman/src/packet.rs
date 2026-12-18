//! The cluster packet (15A §6): one markdown body per diagnosed episode,
//! the richer replacement for per-task park noise. The body is assembled
//! from the packet episode + the verdict + the candidate's task list, in
//! the pinned section shape:
//!
//! ```text
//! ## Foreman — <title>
//! ### Root cause (hypothesis, confidence)
//! ### Evidence
//! ### Options
//! 1. <verb> — <label> — cost — risk — [recommended]
//! ### Foreman status
//! ```
//!
//! The body is bounded ([`PACKET_BODY_CAP`] chars, under the store's
//! 3500-char enqueue truncation so the truncation marker always survives)
//! and the evidence list is capped ([`EVIDENCE_ITEM_CAP`]) — a chatty
//! verdict decorates, never floods the channel.

use chrono::{DateTime, Utc};
use factory_store::ForemanEpisode;

use crate::verdict::ForemanVerdict;

/// The packet body cap: the store truncates enqueued bodies at 3500
/// chars, so the foreman bounds at 3400 and keeps its own marker inside.
pub const PACKET_BODY_CAP: usize = 3_400;
/// Evidence items rendered (the rest are marked omitted).
pub const EVIDENCE_ITEM_CAP: usize = 12;
/// One evidence item / option field char cap.
pub const FIELD_CAP: usize = 300;
/// The root-cause paragraph char cap.
pub const ROOT_CAUSE_CAP: usize = 1_200;

/// Render the episode's cluster packet body. `tasks` is the affected
/// task list for the packet (the candidate's tasks merged with the
/// packet episode's stored set, sorted/deduped by the caller); `now`
/// stamps the foreman-status line.
pub fn render_packet(
    episode: &ForemanEpisode,
    verdict: &ForemanVerdict,
    tasks: &[u64],
    now: DateTime<Utc>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("## Foreman — {}\n", episode.title));

    out.push_str("\n### Root cause (hypothesis, confidence)\n");
    out.push_str(&crate::watcher::trunc_chars(
        verdict.root_cause.trim(),
        ROOT_CAUSE_CAP,
    ));
    out.push_str(&format!("\nconfidence: {}\n", verdict.confidence.as_str()));

    out.push_str("\n### Evidence\n");
    if verdict.evidence.is_empty() {
        out.push_str("- (the verdict cited no evidence)\n");
    }
    for (i, item) in verdict.evidence.iter().enumerate() {
        if i >= EVIDENCE_ITEM_CAP {
            out.push_str(&format!(
                "- … {} more evidence item(s) omitted (bound {EVIDENCE_ITEM_CAP})\n",
                verdict.evidence.len() - EVIDENCE_ITEM_CAP
            ));
            break;
        }
        out.push_str(&format!(
            "- {}\n",
            crate::watcher::trunc_chars(item.trim(), FIELD_CAP)
        ));
    }
    out.push_str(&format!(
        "\naffected tasks: {}\n",
        if tasks.is_empty() {
            "(none)".to_string()
        } else {
            tasks
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        }
    ));

    out.push_str("\n### Options\n");
    if verdict.options.is_empty() {
        out.push_str("(the verdict offered no options)\n");
    }
    for (i, option) in verdict.options.iter().enumerate() {
        let recommended = if option.recommended {
            " — [recommended]"
        } else {
            ""
        };
        out.push_str(&format!(
            "{}. {} — {} — cost: {} — risk: {}{recommended}\n",
            i + 1,
            option.verb.as_str(),
            crate::watcher::trunc_chars(option.label.trim(), FIELD_CAP),
            crate::watcher::trunc_chars(option.cost.trim(), FIELD_CAP),
            crate::watcher::trunc_chars(option.risk.trim(), FIELD_CAP),
        ));
    }

    out.push_str("\n### Foreman status\n");
    // P1 performs no autonomous acts (15A §5 acts land in P3): the status
    // line says what the foreman already did for THIS episode.
    out.push_str(&format!(
        "diagnosed at {}; P1 performs no autonomous acts (watch, diagnose, packet only).\n",
        now.to_rfc3339()
    ));

    if out.chars().count() > PACKET_BODY_CAP {
        let mut bounded = crate::watcher::trunc_chars(&out, PACKET_BODY_CAP.saturating_sub(32));
        bounded.push_str("\n… [packet truncated]\n");
        out = bounded;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verdict::{ForemanConfidence, ForemanOption, ForemanVerb};

    fn verdict() -> ForemanVerdict {
        ForemanVerdict {
            cluster_key: "container-git-provisioning".into(),
            root_cause: "Task containers cannot create git objects: the worktree gitdir link resolves to a path the container cannot write (event #1234, run factory-task47-implementer-1).".into(),
            confidence: ForemanConfidence::High,
            evidence: vec![
                "event #1234: commit blocked".into(),
                "run factory-task47-implementer-1: exit 128".into(),
            ],
            options: vec![
                ForemanOption {
                    verb: ForemanVerb::HealEnv,
                    label: "re-provision container git config".into(),
                    detail: "repair the worktree gitdir wiring".into(),
                    cost: "one env repair".into(),
                    risk: "may not cover every task".into(),
                    recommended: true,
                },
                ForemanOption {
                    verb: ForemanVerb::Human,
                    label: "review the provisioning design".into(),
                    detail: "structural".into(),
                    cost: "human time".into(),
                    risk: "none".into(),
                    recommended: false,
                },
            ],
            autonomous_ok: false,
        }
    }

    fn episode() -> ForemanEpisode {
        ForemanEpisode {
            id: 7,
            cluster_key: "container-git-provisioning".into(),
            title: "container-git-provisioning — gitdir link unwritable".into(),
            task_ids: vec![47, 50],
            status: "diagnosed".into(),
            packet_msg_id: None,
            created_at: "2026-12-18T00:00:00Z".into(),
            updated_at: "2026-12-18T01:00:00Z".into(),
        }
    }

    #[test]
    fn packet_renders_the_pinned_sections() {
        let ep = episode();
        let body = render_packet(&ep, &verdict(), &[47, 50, 53], Utc::now());
        for needle in [
            "## Foreman — container-git-provisioning — gitdir link unwritable",
            "### Root cause (hypothesis, confidence)",
            "confidence: high",
            "### Evidence",
            "- event #1234: commit blocked",
            "affected tasks: 47, 50, 53",
            "### Options",
            "1. heal_env — re-provision container git config — cost: one env repair — risk: may not cover every task — [recommended]",
            "2. human — review the provisioning design",
            "### Foreman status",
            "P1 performs no autonomous acts",
        ] {
            assert!(body.contains(needle), "packet lacks {needle:?}:\n{body}");
        }
        // The non-recommended option carries NO marker.
        let second = body
            .lines()
            .find(|l| l.starts_with("2. "))
            .expect("option 2");
        assert!(!second.contains("[recommended]"), "{second}");
    }

    #[test]
    fn packet_respects_the_body_bound() {
        let ep = episode();
        let mut v = verdict();
        v.root_cause = "x".repeat(5_000);
        v.evidence = (0..40)
            .map(|i| format!("evidence item {i} {}", "y".repeat(200)))
            .collect();
        v.options.push(ForemanOption {
            verb: ForemanVerb::Resume,
            label: "z".repeat(900),
            detail: "d".into(),
            cost: "c".repeat(900),
            risk: "r".repeat(900),
            recommended: false,
        });
        let body = render_packet(&ep, &v, &[47, 50], Utc::now());
        assert!(
            body.chars().count() <= PACKET_BODY_CAP,
            "body exceeded the bound: {}",
            body.chars().count()
        );
        assert!(body.contains("[packet truncated]"), "{body}");
        // The evidence cap marks the omission instead of listing all.
        let body2 = render_packet(
            &ep,
            &{
                let mut v2 = verdict();
                v2.evidence = (0..40).map(|i| format!("item {i}")).collect();
                v2
            },
            &[47],
            Utc::now(),
        );
        assert!(
            body2.contains("28 more evidence item(s) omitted"),
            "{body2}"
        );
        assert!(!body2.contains("item 39"), "{body2}");
    }
}
