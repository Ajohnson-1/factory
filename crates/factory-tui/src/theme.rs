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

/// The ACTIVE tab: bold accent so the selected tab reads at a glance.
pub fn tab_active() -> Style {
    Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

/// An INACTIVE tab: dim grey — visible, never competing with the active one.
pub fn tab_inactive() -> Style {
    Style::default().fg(Color::DarkGray)
}

/// Every action chip in Task 1b is DISABLED (execution lands in Task 2):
/// dim reads as "present but not armed".
pub fn action_disabled() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// Markdown heading styles for the Plan tab (colors live HERE, nowhere
/// else — the theme rule): H1 is the plan's short title, the accent the
/// tab leads with; H2 bold; deeper levels bold + dim.
pub fn md_heading(level: usize) -> Style {
    match level {
        1 => Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
        2 => Style::default().add_modifier(Modifier::BOLD),
        _ => Style::default().add_modifier(Modifier::BOLD | Modifier::DIM),
    }
}

/// Markdown decoration: code fences, rules, quotes, table separators.
pub fn md_dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}
