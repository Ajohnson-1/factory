//! The one place colors live (Task 1a): the state-name text and the
//! per-state style, plus the selection highlight. `TaskState` has no
//! `Display` (`factory status` prints the Debug form), so the name text is
//! an exhaustive match over the variants. The state name is ALWAYS rendered
//! as text — color is decoration, never the only signal.

use factory_core::state::TaskState;
use ratatui::style::{Color, Modifier, Style};

/// The variant name of a task state, as rendered text.
pub fn state_name(state: TaskState) -> &'static str {
    match state {
        TaskState::Received => "Received",
        TaskState::Planning => "Planning",
        TaskState::AwaitingAnswer => "AwaitingAnswer",
        TaskState::AwaitingPlanApproval => "AwaitingPlanApproval",
        TaskState::Approved => "Approved",
        TaskState::Implementing => "Implementing",
        TaskState::PrOpen => "PrOpen",
        TaskState::ChecksAndReview => "ChecksAndReview",
        TaskState::AwaitingMerge => "AwaitingMerge",
        TaskState::Escalated => "Escalated",
        TaskState::HumanTakeover => "HumanTakeover",
        TaskState::Merged => "Merged",
        TaskState::Cancelled => "Cancelled",
        TaskState::Rejected => "Rejected",
    }
}

/// The state's color: Merged green, Escalated yellow, Rejected/Cancelled
/// dim grey, every active state the terminal default.
pub fn state_style(state: TaskState) -> Style {
    match state {
        TaskState::Merged => Style::default().fg(Color::Green),
        TaskState::Escalated => Style::default().fg(Color::Yellow),
        TaskState::Rejected | TaskState::Cancelled => Style::default().fg(Color::DarkGray),
        _ => Style::default(),
    }
}

/// The selected-row highlight: REVERSED so it reads on any palette.
pub fn highlight_style() -> Style {
    Style::default().add_modifier(Modifier::REVERSED)
}
