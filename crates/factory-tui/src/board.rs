//! The board pane: a titled block around the FILTERED task table —
//! id/repo/state/tier/pr/lease — with the selected row highlighted,
//! `board_scroll` as the first visible row, and a one-line filter strip at
//! the bottom. Fixed column constraints (Task 1a); overflowing cells
//! truncate.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::Style,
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

pub fn draw(f: &mut Frame, area: Rect, app: &App) {
    let block = Block::bordered().title("factory tasks (read-only)");
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Inside the border: the table above the one-line filter strip.
    let [main, strip] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);

    // Selection is rendered through the selected row's OWN style, never
    // through TableState::select: ratatui 0.29's get_row_bounds scrolls
    // the rendered window until a SELECTED row is visible, which would
    // override `board_scroll` on every draw (freezing wheel/PgDn board
    // scrolling) and desync layout::board_row_at's click mapping. With
    // selected = None the offset is honored exactly; keep_selection_in_view
    // (app.rs) drags the scroll along selection moves instead.
    let mut state = TableState::default();
    *state.offset_mut() = app.board_scroll as usize;
    let table = Table::new(visible_rows(app), WIDTHS).header(Row::new(HEADER));
    f.render_stateful_widget(table, main, &mut state);
    f.render_widget(Paragraph::new(strip_text(app)), strip);
}

/// The rows passing the active filters, in row order.
fn visible_rows(app: &App) -> Vec<Row<'_>> {
    app.visible
        .iter()
        .enumerate()
        .filter_map(|(vis, &i)| app.rows.get(i).map(|row| (vis, row)))
        .map(|(vis, row)| {
            let style = if vis == app.selected {
                theme::highlight_style()
            } else {
                Style::default()
            };
            Row::new([
                Cell::from(row.id.to_string()),
                Cell::from(row.repo.as_str()),
                Cell::from(theme::state_name(row.state)).style(theme::state_style(row.state)),
                Cell::from(row.tier.as_deref().unwrap_or("-")),
                Cell::from(row.pr_url.as_deref().unwrap_or("-")),
                Cell::from(row.lease_owner.as_deref().unwrap_or("-")),
            ])
            .style(style)
        })
        .collect()
}

/// The bottom strip: the active filters and the visible/total counts, or
/// the filter key hints when nothing is filtered.
fn strip_text(app: &App) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(s) = app.state_filter {
        parts.push(format!("f:{}", theme::state_name(s)));
    }
    if let Some(r) = app.repo_filter.as_deref() {
        parts.push(format!("r:{r}"));
    }
    if !app.query.is_empty() {
        parts.push(format!("/{}", app.query));
    }
    if parts.is_empty() {
        "no filters — f state · r repo · / search".to_string()
    } else {
        format!(
            "{} — {} of {} tasks",
            parts.join(" · "),
            app.visible.len(),
            app.rows.len()
        )
    }
}
