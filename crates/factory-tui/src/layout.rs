//! One-screen geometry: the four panes (header / board / detail / actions)
//! and the hit-test helpers the mouse path uses. The tab-width table lives
//! here and the tab renderer in `tabs` consumes it, so hit-testing and
//! drawing can never disagree about where a tab is.

use ratatui::layout::{Constraint, Layout, Position, Rect};
/// Tab-bar cell width: the longest tab label ("[3 Escalation]" = 14 chars)
/// plus one space of breathing room. The renderer places tab `i` at
/// `x + i * TAB_WIDTH`; `tab_at` divides by the same constant.
pub const TAB_WIDTH: u16 = 15;

/// The four panes of the one-screen layout.
#[derive(Debug, Clone, Copy)]
pub struct Areas {
    pub header: Rect,
    pub board: Rect,
    pub detail: Rect,
    pub actions: Rect,
}

/// Split the screen: a one-line header, a two-line action bar, and the
/// middle row split 40/60 between board and detail.
pub fn areas(area: Rect) -> Areas {
    let [header, middle, actions] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(2),
    ])
    .areas(area);
    let [board, detail] =
        Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)]).areas(middle);
    Areas {
        header,
        board,
        detail,
        actions,
    }
}

/// Which pane a screen coordinate lands in (None only outside every pane).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Header,
    Board,
    Detail,
    Actions,
}

pub fn pane_at(a: &Areas, x: u16, y: u16) -> Option<Pane> {
    for (pane, rect) in [
        (Pane::Header, a.header),
        (Pane::Board, a.board),
        (Pane::Detail, a.detail),
        (Pane::Actions, a.actions),
    ] {
        if rect.contains(Position::from((x, y))) {
            return Some(pane);
        }
    }
    None
}

/// Which VISIBLE row a click landed on in the board pane, or None.
///
/// The board pane is a bordered block: top border (1) + table header (1)
/// above the first data row, and the filter strip (1) + bottom border
/// below the last. `scroll` is the board pane's first visible row, so the
/// click maps to `scroll + (y - first_data_row)` in `visible` order.
pub fn board_row_at(a: &Areas, scroll: u16, visible_len: usize, x: u16, y: u16) -> Option<usize> {
    let b = a.board;
    if !b.contains(Position::from((x, y))) {
        return None;
    }
    let first_data = b.y + 2;
    // Bottom border + filter strip excluded: last data row is height-3.
    let last_data = b.y + b.height.saturating_sub(2);
    if y < first_data || y >= last_data {
        return None;
    }
    let vis = scroll as usize + (y - first_data) as usize;
    if vis < visible_len {
        Some(vis)
    } else {
        None
    }
}

/// Which tab a click landed on: the tab bar is the first line inside the
/// detail block's top border, cells `TAB_WIDTH` wide from the inner left.
pub fn tab_at(a: &Areas, x: u16, y: u16) -> Option<usize> {
    let d = a.detail;
    if d.height < 2 || y != d.y + 1 || x < d.x + 1 || x >= d.right() {
        return None;
    }
    let idx = (x - d.x - 1) as usize / TAB_WIDTH as usize;
    if idx < crate::tabs::TAB_LABELS.len() {
        Some(idx)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn areas_100x24() -> Areas {
        areas(Rect::new(0, 0, 100, 24))
    }

    #[test]
    fn panes_split_header_board_detail_actions() {
        let a = areas_100x24();
        assert_eq!(a.header.height, 1);
        assert_eq!(a.actions.height, 2);
        // Middle row: 24 - 1 - 2 = 21, split 40/60 => board 8, detail 12
        // (Percentage(40) of 21 floors to 8; the remainder stays with the
        // last pane — exact split is ratatui's, the invariant is the order).
        assert_eq!(a.board.width + a.detail.width, 100);
        assert!(a.board.width < a.detail.width);
        assert_eq!(pane_at(&a, 0, 0), Some(Pane::Header), "header row");
        assert_eq!(pane_at(&a, 5, 5), Some(Pane::Board));
        assert_eq!(pane_at(&a, 95, 5), Some(Pane::Detail));
        assert_eq!(pane_at(&a, 5, 23), Some(Pane::Actions));
    }

    #[test]
    fn board_row_at_skips_border_header_and_strip() {
        let a = areas_100x24();
        let b = a.board; // y 1..=20
                         // Top border and header row: no data row.
        assert_eq!(board_row_at(&a, 0, 10, b.x, b.y), None);
        assert_eq!(board_row_at(&a, 0, 10, b.x, b.y + 1), None);
        // First data row.
        assert_eq!(board_row_at(&a, 0, 10, b.x + 1, b.y + 2), Some(0));
        // Scroll shifts the mapping.
        assert_eq!(board_row_at(&a, 3, 10, b.x + 1, b.y + 2), Some(3));
        // Past the visible list: no row.
        assert_eq!(board_row_at(&a, 0, 2, b.x + 1, b.y + 4), None);
        // Filter strip + bottom border: no row.
        assert_eq!(board_row_at(&a, 0, 100, b.x, b.y + b.height - 1), None);
        assert_eq!(board_row_at(&a, 0, 100, b.x, b.y + b.height - 2), None);
    }

    #[test]
    fn tab_at_maps_cells_to_tabs() {
        // 160 cols like the render tests: the detail pane starts at 64 and
        // all six 15-wide tab cells fit inside it.
        let a = areas(Rect::new(0, 0, 160, 24));
        let d = a.detail;
        // Only the first inner line is the tab bar.
        assert_eq!(tab_at(&a, d.x + 1, d.y + 1), Some(0));
        assert_eq!(tab_at(&a, d.x + 1 + TAB_WIDTH, d.y + 1), Some(1));
        assert_eq!(tab_at(&a, d.x + 1 + 4 * TAB_WIDTH, d.y + 1), Some(4));
        assert_eq!(tab_at(&a, d.x + 1 + 5 * TAB_WIDTH, d.y + 1), Some(5));
        assert_eq!(tab_at(&a, d.x + 1, d.y + 2), None);
        assert_eq!(tab_at(&a, d.x, d.y + 1), None);
    }
}
