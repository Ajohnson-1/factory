//! The state → action legality table (design §5), pure and table-driven.
//! Task 1b renders every offered action DISABLED with the reason "actions
//! land in Task 2"; Task 2 wires execution. `allowed` derives from the
//! projection state, never from strings.

use factory_core::state::TaskState;

/// The human decision verbs (design §5). Task 2 gives each one a CLI-twin
/// write path; 1b only offers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Approve,
    Resume,
    Abandon,
    Ack,
    Answer,
    FindingFalsePositive,
}

impl Action {
    /// The chip label rendered in the action bar.
    pub fn label(self) -> &'static str {
        match self {
            Action::Approve => "approve",
            Action::Resume => "resume",
            Action::Abandon => "abandon",
            Action::Ack => "ack",
            Action::Answer => "answer",
            Action::FindingFalsePositive => "finding false-positive",
        }
    }
}

/// Context beyond the state. 1b always passes `selected_finding: None`
/// (no findings-row selection exists yet); Task 2 wires it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ctx {
    pub selected_finding: Option<i64>,
}

/// The actions legal for `state` under `ctx` (design §5 table):
/// - `AwaitingPlanApproval` → approve
/// - `Escalated` → resume, abandon, ack
/// - `AwaitingAnswer` → answer
/// - any state with a selected finding → finding false-positive
pub fn allowed(state: TaskState, ctx: &Ctx) -> Vec<Action> {
    let mut acts = match state {
        TaskState::AwaitingPlanApproval => vec![Action::Approve],
        TaskState::Escalated => vec![Action::Resume, Action::Abandon, Action::Ack],
        TaskState::AwaitingAnswer => vec![Action::Answer],
        _ => Vec::new(),
    };
    if ctx.selected_finding.is_some() {
        acts.push(Action::FindingFalsePositive);
    }
    acts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `TaskState` variant, in the board's cycle order.
    const ALL_STATES: [TaskState; 14] = [
        TaskState::Received,
        TaskState::Planning,
        TaskState::AwaitingAnswer,
        TaskState::AwaitingPlanApproval,
        TaskState::Approved,
        TaskState::Implementing,
        TaskState::PrOpen,
        TaskState::ChecksAndReview,
        TaskState::AwaitingMerge,
        TaskState::Escalated,
        TaskState::HumanTakeover,
        TaskState::Merged,
        TaskState::Cancelled,
        TaskState::Rejected,
    ];

    /// The design §5 table: state → offered actions (no findings ctx).
    fn expected(state: TaskState) -> Vec<Action> {
        match state {
            TaskState::AwaitingPlanApproval => vec![Action::Approve],
            TaskState::Escalated => vec![Action::Resume, Action::Abandon, Action::Ack],
            TaskState::AwaitingAnswer => vec![Action::Answer],
            _ => Vec::new(),
        }
    }

    #[test]
    fn legality_table_covers_every_state_variant() {
        assert_eq!(
            ALL_STATES.len(),
            14,
            "every TaskState variant must be listed"
        );
        let ctx = Ctx::default();
        for state in ALL_STATES {
            assert_eq!(
                allowed(state, &ctx),
                expected(state),
                "wrong legality for {state:?}"
            );
        }
    }

    #[test]
    fn selected_finding_adds_false_positive_in_every_state() {
        let ctx = Ctx {
            selected_finding: Some(7),
        };
        for state in ALL_STATES {
            let mut want = expected(state);
            want.push(Action::FindingFalsePositive);
            assert_eq!(allowed(state, &ctx), want, "findings ctx for {state:?}");
        }
    }

    #[test]
    fn no_ctx_means_no_finding_action() {
        // The findings verb is offered ONLY with a selected finding row.
        for state in ALL_STATES {
            assert!(!allowed(state, &Ctx::default()).contains(&Action::FindingFalsePositive));
        }
    }
}
