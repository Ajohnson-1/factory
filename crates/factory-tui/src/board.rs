//! The single board pane: a titled block around one table — id/repo/state/
//! tier/pr/lease — with the selected row highlighted and a one-line error
//! strip at the bottom when the last snapshot failed. Fixed column
//! constraints; overflowing cells truncate.

use ratatui::{
    layout::{Constraint, Layout},
    widgets::{Block, Cell, Paragraph, Row, Table, TableState},
    Frame,
};

use crate::app::App;
use crate::theme;

/// Fixed column widths. `pr` is the flexible column (PR URLs are long and
/// truncate first); the rest are sized to their content domain.
const WIDTHS: [Constraint; 6] = [
    Constraint::Length(5),  // id
    Constraint::Length(16), // repo
    Constraint::Length(20), // state
    Constraint::Length(6),  // tier
    Constraint::Fill(1),    // pr
    Constraint::Length(14), // lease
];

const HEADER: [&str; 6] = ["id", "repo", "state", "tier", "pr", "lease"];

pub fn draw(f: &mut Frame, app: &App) {
    let mut state = TableState::default();
    if !app.rows.is_empty() {
        state.select(Some(app.selected));
    }
    let table = Table::new(task_rows(app), WIDTHS)
        .header(Row::new(HEADER))
        .row_highlight_style(theme::highlight_style())
        .block(Block::bordered().title("factory tasks (read-only)"));
    match &app.error {
        Some(error) => {
            let [main, err] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(f.area());
            f.render_stateful_widget(table, main, &mut state);
            f.render_widget(Paragraph::new(error.as_str()), err);
        }
        None => f.render_stateful_widget(table, f.area(), &mut state),
    }
}

fn task_rows(app: &App) -> Vec<Row<'_>> {
    app.rows
        .iter()
        .map(|row| {
            Row::new([
                Cell::from(row.id.to_string()),
                Cell::from(row.repo.as_str()),
                Cell::from(theme::state_name(row.state)).style(theme::state_style(row.state)),
                Cell::from(row.tier.as_deref().unwrap_or("-")),
                Cell::from(row.pr_url.as_deref().unwrap_or("-")),
                Cell::from(row.lease_owner.as_deref().unwrap_or("-")),
            ])
        })
        .collect()
}
