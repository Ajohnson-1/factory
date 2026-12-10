//! UI state: the latest snapshot rows + the selected task's detail bundle,
//! filters, focus, scroll, and input mode. Pure data + key/mouse handling;
//! no IO, no store. `q` quits in every mode except search input (there it
//! types); Ctrl-C quits from EVERY mode (raw mode delivers it as a key,
//! never SIGINT). Every other key is focus- and mode-aware.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use factory_core::state::TaskState;
use factory_store::TaskRow;
use ratatui::layout::Rect;

use crate::detail::DetailData;
use crate::layout::{self, Pane};
use crate::theme;

/// Double-click window: a second Left press on the SAME cell within this
/// window opens the detail pane.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

/// Keyboard page step (PgUp/PgDn): the pane height is not known to the
/// pure key handler, so pages are a fixed slice.
const PAGE: u16 = 10;

/// The `f` filter cycle order — every `TaskState` variant, board order; the
/// crate's single source of truth for the full variant list (the legality
/// tests in actions.rs iterate it, so a new variant cannot silently drop
/// out of the filter cycle OR the legality table).
pub(crate) const STATE_CYCLE: [TaskState; 14] = [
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

/// Which pane the keyboard moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    #[default]
    Board,
    Detail,
}

/// The keyboard input mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Input {
    #[default]
    None,
    Search,
}

#[derive(Default)]
pub struct App {
    pub(crate) rows: Vec<TaskRow>,
    /// Indices into `rows` passing the active filters, in row order.
    pub(crate) visible: Vec<usize>,
    /// Index into `visible` (never into `rows`).
    pub(crate) selected: usize,
    pub(crate) detail: Option<DetailData>,
    pub(crate) focus: Focus,
    pub(crate) input: Input,
    /// 0..=5 — the detail tab index.
    pub(crate) tab: usize,
    pub(crate) help: bool,
    pub(crate) state_filter: Option<TaskState>,
    pub(crate) repo_filter: Option<String>,
    pub(crate) query: String,
    pub(crate) board_scroll: u16,
    pub(crate) detail_scroll: u16,
    /// Last Left-press cell + time, for double-click detection.
    pub(crate) last_click: Option<(u16, u16, Instant)>,
    pub(crate) quit: bool,
    pub(crate) error: Option<String>,
}

impl App {
    /// Install a fresh snapshot (rows + the selected task's detail) and
    /// re-run the filters.
    pub fn set_snapshot(&mut self, rows: Vec<TaskRow>, detail: Option<DetailData>) {
        self.rows = rows;
        self.detail = detail;
        self.refilter();
    }

    /// The last store error verbatim (None clears the strip).
    pub fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    /// Recompute `visible` from the active filters and clamp the selection
    /// and board scroll into range.
    pub fn refilter(&mut self) {
        self.visible = filter_indices(
            &self.rows,
            self.state_filter.as_ref(),
            self.repo_filter.as_deref(),
            &self.query,
        );
        let prev = self.selected;
        let last = self.visible.len().saturating_sub(1);
        if self.selected > last {
            self.selected = last;
        }
        if self.selected != prev {
            // The detail pane now belongs to another task: start at top,
            // and keep the (new) selection inside the board's window.
            self.detail_scroll = 0;
            self.keep_selection_in_view();
        }
        let max_scroll = self.board_scroll_max();
        if self.board_scroll > max_scroll {
            self.board_scroll = max_scroll;
        }
    }

    /// The selected task's id (None when nothing is visible).
    pub fn selected_task_id(&self) -> Option<u64> {
        self.selected_row().map(|r| r.id)
    }

    /// The selected board row (None when nothing is visible).
    pub fn selected_row(&self) -> Option<&TaskRow> {
        self.visible
            .get(self.selected)
            .and_then(|&i| self.rows.get(i))
    }

    /// Move the selection (index into `visible`); a change resets the
    /// detail scroll — the pane now shows another task — and drags the
    /// board scroll so the selected row stays inside the pane's window.
    fn select(&mut self, vis: usize) {
        if vis != self.selected {
            self.selected = vis;
            self.detail_scroll = 0;
            self.keep_selection_in_view();
        }
    }

    /// Keep `selected` inside the board's visible window. The draw path
    /// lets `board_scroll` own the table's offset (TableState stays
    /// unselected so ratatui honors it exactly), so selection moves must
    /// move the scroll with them: PAGE stands in for the pane height,
    /// which the pure handler does not know. View moves (wheel, PgUp/PgDn)
    /// deliberately do NOT call this — scrolling away from the selection
    /// is the point of those keys.
    fn keep_selection_in_view(&mut self) {
        let sel = self.selected as u16;
        if sel < self.board_scroll {
            self.board_scroll = sel;
        } else if sel >= self.board_scroll.saturating_add(PAGE) {
            self.board_scroll = sel + 1 - PAGE;
        }
        let max_scroll = self.board_scroll_max();
        if self.board_scroll > max_scroll {
            self.board_scroll = max_scroll;
        }
    }

    /// The maximum `board_scroll`: the index of the last visible row (0
    /// when nothing is visible). ONE bound, expressed once — the wheel,
    /// paging, the selection drags, and the post-filter clamp all use it;
    /// the view owns the offset, so the last row is always reachable.
    fn board_scroll_max(&self) -> u16 {
        self.visible.len().saturating_sub(1) as u16
    }

    /// Key handling. `q` quits in every mode except search input; `Esc`
    /// closes help, then clears search, then returns Detail → Board.
    pub fn handle_key(&mut self, code: KeyCode) {
        if code == KeyCode::Char('q') && self.input != Input::Search {
            self.quit = true;
            return;
        }
        if code == KeyCode::Esc {
            if self.help {
                self.help = false;
            } else if self.input == Input::Search {
                self.query.clear();
                self.input = Input::None;
                self.refilter();
            } else if self.focus == Focus::Detail {
                self.focus = Focus::Board;
            }
            return;
        }
        match self.input {
            Input::Search => match code {
                KeyCode::Char(c) => {
                    self.query.push(c);
                    self.refilter();
                }
                KeyCode::Backspace => {
                    self.query.pop();
                    self.refilter();
                }
                _ => {}
            },
            Input::None => match code {
                KeyCode::Char('?') => self.help = !self.help,
                KeyCode::Char('/') => self.input = Input::Search,
                KeyCode::Char('f') => self.cycle_state(),
                KeyCode::Char('r') => self.cycle_repo(),
                KeyCode::Char(c) if ('1'..='6').contains(&c) => {
                    self.tab = c as usize - '1' as usize;
                    self.focus = Focus::Detail;
                    self.detail_scroll = 0;
                }
                KeyCode::Enter | KeyCode::Tab => {
                    self.focus = match self.focus {
                        Focus::Board => Focus::Detail,
                        Focus::Detail => Focus::Board,
                    };
                }
                KeyCode::Char('j') | KeyCode::Down => self.move_down(),
                KeyCode::Char('k') | KeyCode::Up => self.move_up(),
                KeyCode::Char('g') => self.move_top(),
                KeyCode::Char('G') => self.move_bottom(),
                KeyCode::PageDown => self.page(1),
                KeyCode::PageUp => self.page(-1),
                _ => {}
            },
        }
    }

    /// Key handling WITH modifiers: Ctrl-C quits from every mode, search
    /// input included. crossterm's raw mode clears ISIG, so the kernel
    /// never converts Ctrl-C to SIGINT in this stack — the byte arrives
    /// here as a key, and an ignored Ctrl-C is the operator's reflexive
    /// exit doing nothing (the 2026-12-10 field report). Everything else
    /// delegates to [`handle_key`].
    pub(crate) fn handle_key_event(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }
        self.handle_key(key.code);
    }

    /// Mouse handling for the full screen `area`: Left-down selects a board
    /// row or a tab (header/action-bar clicks are no-ops); a second Left
    /// down on the SAME cell within [`DOUBLE_CLICK`] opens the detail pane
    /// for that board row; the wheel scrolls the FOCUSED pane.
    pub fn handle_mouse(&mut self, m: MouseEvent, area: Rect) {
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let (x, y) = (m.column, m.row);
                let now = Instant::now();
                let double = self.last_click.is_some_and(|(px, py, t)| {
                    px == x && py == y && now.duration_since(t) < DOUBLE_CLICK
                });
                self.last_click = Some((x, y, now));
                let areas = layout::areas(area);
                let on_board =
                    layout::board_row_at(&areas, self.board_scroll, self.visible.len(), x, y);
                if double {
                    if let Some(vis) = on_board {
                        self.select(vis);
                        self.focus = Focus::Detail;
                    }
                    return;
                }
                match layout::pane_at(&areas, x, y) {
                    Some(Pane::Board) => {
                        if let Some(vis) = on_board {
                            self.select(vis);
                        }
                    }
                    Some(Pane::Detail) => {
                        if let Some(tab) = layout::tab_at(&areas, x, y) {
                            self.tab = tab;
                            self.focus = Focus::Detail;
                        }
                    }
                    // Header and action bar: clicks do nothing (1b).
                    _ => {}
                }
            }
            MouseEventKind::ScrollUp => self.scroll_focused(-1),
            MouseEventKind::ScrollDown => self.scroll_focused(1),
            _ => {}
        }
    }

    fn scroll_focused(&mut self, dir: i32) {
        match self.focus {
            Focus::Board => {
                let max = self.board_scroll_max() as i32;
                let next = (self.board_scroll as i32 + dir).clamp(0, max);
                self.board_scroll = next as u16;
            }
            Focus::Detail => {
                self.detail_scroll = if dir < 0 {
                    self.detail_scroll.saturating_sub((-dir) as u16)
                } else {
                    self.detail_scroll.saturating_add(dir as u16)
                };
            }
        }
    }

    fn move_down(&mut self) {
        match self.focus {
            Focus::Board => {
                let last = self.visible.len().saturating_sub(1);
                self.select(self.selected.saturating_add(1).min(last));
            }
            Focus::Detail => self.detail_scroll = self.detail_scroll.saturating_add(1),
        }
    }

    fn move_up(&mut self) {
        match self.focus {
            Focus::Board => self.select(self.selected.saturating_sub(1)),
            Focus::Detail => self.detail_scroll = self.detail_scroll.saturating_sub(1),
        }
    }

    fn move_top(&mut self) {
        match self.focus {
            Focus::Board => self.select(0),
            Focus::Detail => self.detail_scroll = 0,
        }
    }

    fn move_bottom(&mut self) {
        match self.focus {
            Focus::Board => {
                let last = self.visible.len().saturating_sub(1);
                self.select(last);
            }
            // Content height is not known to the pure handler: scroll past
            // the end (the renderer clips to the last line).
            Focus::Detail => self.detail_scroll = u16::MAX,
        }
    }

    fn page(&mut self, dir: i32) {
        match self.focus {
            Focus::Board => {
                let next = (self.board_scroll as i32 + dir * PAGE as i32).max(0) as u16;
                let max = self.board_scroll_max();
                self.board_scroll = next.min(max);
            }
            Focus::Detail => {
                self.detail_scroll = if dir < 0 {
                    self.detail_scroll.saturating_sub(PAGE)
                } else {
                    self.detail_scroll.saturating_add(PAGE)
                };
            }
        }
    }

    /// `f`: None → each state in [`STATE_CYCLE`] → None.
    fn cycle_state(&mut self) {
        self.state_filter = match self.state_filter {
            None => Some(STATE_CYCLE[0]),
            Some(s) => STATE_CYCLE
                .iter()
                .position(|x| *x == s)
                .and_then(|i| STATE_CYCLE.get(i + 1).copied()),
        };
        self.refilter();
    }

    /// `r`: None → each repo (sorted, deduped) → None.
    fn cycle_repo(&mut self) {
        let mut repos: Vec<&str> = self.rows.iter().map(|r| r.repo.as_str()).collect();
        repos.sort_unstable();
        repos.dedup();
        self.repo_filter = match &self.repo_filter {
            None => repos.first().map(|s| s.to_string()),
            Some(cur) => repos
                .iter()
                .position(|r| r == cur)
                .and_then(|i| repos.get(i + 1))
                .map(|s| s.to_string()),
        };
        self.refilter();
    }
}

/// The pure filter: indices of `rows` matching state + repo + a
/// case-insensitive substring over id/repo/state/tier/pr/lease.
pub fn filter_indices(
    rows: &[TaskRow],
    state: Option<&TaskState>,
    repo: Option<&str>,
    query: &str,
) -> Vec<usize> {
    let q = query.to_lowercase();
    rows.iter()
        .enumerate()
        .filter(|(_, r)| {
            if let Some(s) = state {
                if r.state != *s {
                    return false;
                }
            }
            if let Some(repo) = repo {
                if r.repo != repo {
                    return false;
                }
            }
            if !q.is_empty() {
                let hay = format!(
                    "{} {} {} {} {} {} {}",
                    r.id,
                    r.repo,
                    theme::state_name(r.state),
                    r.tier.as_deref().unwrap_or("-"),
                    r.pr_url.as_deref().unwrap_or("-"),
                    r.lease_owner.as_deref().unwrap_or("-"),
                    r.lease_expires_at.as_deref().unwrap_or("-"),
                )
                .to_lowercase();
                if !hay.contains(&q) {
                    return false;
                }
            }
            true
        })
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn row(id: u64, repo: &str, state: TaskState) -> TaskRow {
        TaskRow {
            id,
            repo: repo.to_string(),
            state,
            pr_url: None,
            tier: None,
            lease_owner: None,
            lease_expires_at: None,
        }
    }

    fn app_with(rows: Vec<TaskRow>) -> App {
        let mut app = App::default();
        app.set_snapshot(rows, None);
        app
    }

    fn mouse(kind: MouseEventKind, col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: col,
            row,
            modifiers: KeyModifiers::empty(),
        }
    }

    #[test]
    fn filters_narrow_the_visible_list() {
        let rows = vec![
            row(1, "discordmod", TaskState::Escalated),
            row(2, "widgetry", TaskState::Implementing),
            row(3, "discordmod", TaskState::Implementing),
        ];
        // State filter.
        assert_eq!(
            filter_indices(&rows, Some(&TaskState::Implementing), None, ""),
            vec![1, 2]
        );
        // Repo filter.
        assert_eq!(
            filter_indices(&rows, None, Some("discordmod"), ""),
            vec![0, 2]
        );
        // Combined.
        assert_eq!(
            filter_indices(&rows, Some(&TaskState::Escalated), Some("discordmod"), ""),
            vec![0]
        );
        // Case-insensitive substring over id/repo/state/tier/pr/lease.
        assert_eq!(filter_indices(&rows, None, None, "WIDGETRY"), vec![1]);
        assert_eq!(filter_indices(&rows, None, None, "escalated"), vec![0]);
        assert_eq!(filter_indices(&rows, None, None, "3"), vec![2]);
        // No match.
        assert!(filter_indices(&rows, None, None, "zzz").is_empty());
    }

    #[test]
    fn selection_clamps_when_filters_shrink() {
        let mut app = app_with(vec![
            row(1, "a", TaskState::Received),
            row(2, "a", TaskState::Received),
            row(3, "a", TaskState::Received),
        ]);
        app.handle_key(KeyCode::Char('G'));
        assert_eq!(app.selected, 2);
        // Filtering to zero rows clamps the selection to 0.
        app.state_filter = Some(TaskState::Merged);
        app.refilter();
        assert!(app.visible.is_empty());
        assert_eq!(app.selected, 0);
        assert_eq!(app.selected_task_id(), None);
        // A partial filter clamps the same way.
        app.state_filter = Some(TaskState::Received);
        app.repo_filter = Some("b".to_string());
        app.refilter();
        assert!(app.visible.is_empty());
    }

    #[test]
    fn help_overlay_toggles_and_esc_closes_it_first() {
        let mut app = app_with(vec![row(1, "a", TaskState::Received)]);
        app.handle_key(KeyCode::Char('?'));
        assert!(app.help);
        // '2' jumps to a detail tab (focus Detail); Esc must close HELP
        // first and leave the focus untouched.
        app.handle_key(KeyCode::Char('2'));
        assert_eq!(app.focus, Focus::Detail);
        app.handle_key(KeyCode::Esc);
        assert!(!app.help);
        assert_eq!(app.focus, Focus::Detail, "Esc closed help, focus untouched");
        // The next Esc walks Detail → Board.
        app.handle_key(KeyCode::Esc);
        assert_eq!(app.focus, Focus::Board);
    }

    #[test]
    fn focus_toggles_and_tabs_jump_to_detail() {
        let mut app = app_with(vec![row(1, "a", TaskState::Received)]);
        assert_eq!(app.focus, Focus::Board);
        app.handle_key(KeyCode::Enter);
        assert_eq!(app.focus, Focus::Detail);
        app.handle_key(KeyCode::Tab);
        assert_eq!(app.focus, Focus::Board);
        app.handle_key(KeyCode::Char('3'));
        assert_eq!(app.tab, 2);
        assert_eq!(app.focus, Focus::Detail);
        // Esc returns Detail → Board.
        app.handle_key(KeyCode::Esc);
        assert_eq!(app.focus, Focus::Board);
        // 1-5 map to tabs 0-4.
        for (key, tab) in [('1', 0usize), ('2', 1), ('3', 2), ('4', 3), ('5', 4)] {
            app.handle_key(KeyCode::Char(key));
            assert_eq!(app.tab, tab);
        }
    }

    #[test]
    fn search_mode_types_and_esc_clears() {
        let mut app = app_with(vec![
            row(1, "discordmod", TaskState::Received),
            row(2, "widgetry", TaskState::Received),
        ]);
        app.handle_key(KeyCode::Char('/'));
        assert_eq!(app.input, Input::Search);
        // In search mode every char types (including q — it must not quit).
        for c in "widgq".chars() {
            app.handle_key(KeyCode::Char(c));
        }
        assert!(!app.quit, "q must type, never quit, inside search input");
        assert_eq!(app.query, "widgq");
        // No row matches "widgq" => nothing visible.
        assert!(app.visible.is_empty());
        // Backspace edits the query.
        app.handle_key(KeyCode::Backspace);
        assert_eq!(app.query, "widg");
        assert_eq!(app.visible, vec![1]);
        // Esc clears the query and leaves search mode.
        app.handle_key(KeyCode::Esc);
        assert_eq!(app.input, Input::None);
        assert!(app.query.is_empty());
        assert_eq!(app.visible.len(), 2);
        // q quits outside search.
        app.handle_key(KeyCode::Char('q'));
        assert!(app.quit);
    }

    #[test]
    fn ctrl_c_quits_from_every_mode_including_search() {
        // crossterm's raw mode clears ISIG: Ctrl-C arrives as a KEY event,
        // never SIGINT (field-verified 2026-12-10: the byte ran all the way
        // to timeout without killing the process). An ignored Ctrl-C is the
        // operator's reflexive exit doing nothing — it quits from EVERY
        // mode, search input included, where plain q types.
        let mut app = App::default();
        app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit, "Ctrl-C must quit from the board");

        let mut app = app_with(vec![row(1, "a", TaskState::Received)]);
        app.focus = Focus::Detail;
        app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit, "Ctrl-C must quit from detail focus");

        let mut app = app_with(vec![row(1, "a", TaskState::Received)]);
        app.input = Input::Search;
        app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit, "Ctrl-C must quit even inside search input");

        // a plain (unmodified) c is unbound and inert — only Ctrl-C quits
        let mut app = App::default();
        app.handle_key(KeyCode::Char('c'));
        assert!(!app.quit, "plain c must never quit");
        app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        assert!(!app.quit, "unmodified c must never quit");
    }

    #[test]
    fn mouse_click_selects_row_and_tab() {
        let area = Rect::new(0, 0, 160, 24);
        let a = layout::areas(area);
        let mut app = app_with(vec![
            row(1, "a", TaskState::Received),
            row(2, "a", TaskState::Received),
            row(3, "a", TaskState::Received),
        ]);
        // Click the second data row of the board pane (border + header
        // above it, inside the pane).
        let y = a.board.y + 3;
        app.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), a.board.x + 2, y),
            area,
        );
        assert_eq!(app.selected, 1);
        assert_eq!(
            app.focus,
            Focus::Board,
            "a single click selects, never jumps"
        );
        // Click a tab cell: selects the tab and focuses Detail.
        let tx = a.detail.x + 1 + 2 * layout::TAB_WIDTH + 1;
        app.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), tx, a.detail.y + 1),
            area,
        );
        assert_eq!(app.tab, 2);
        assert_eq!(app.focus, Focus::Detail);
        // Header and action-bar clicks are no-ops.
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 0), area);
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 23), area);
        assert_eq!(app.tab, 2);
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn mouse_double_click_opens_detail() {
        let area = Rect::new(0, 0, 160, 24);
        let a = layout::areas(area);
        let mut app = app_with(vec![
            row(1, "a", TaskState::Received),
            row(2, "a", TaskState::Received),
        ]);
        let y = a.board.y + 3; // second data row
        let x = a.board.x + 2;
        // First press: selects only.
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y), area);
        assert_eq!(app.selected, 1);
        assert_eq!(app.focus, Focus::Board);
        // Second press on the SAME cell within the window: opens detail.
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y), area);
        assert_eq!(app.focus, Focus::Detail);
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn mouse_wheel_scrolls_the_focused_pane() {
        let area = Rect::new(0, 0, 160, 24);
        let mut app = app_with(vec![
            row(1, "a", TaskState::Received),
            row(2, "a", TaskState::Received),
        ]);
        // Board focus: wheel scrolls the board.
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, 5, 5), area);
        assert_eq!(app.board_scroll, 1);
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, 5, 5), area);
        assert_eq!(app.board_scroll, 0);
        // Clamped at the top.
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, 5, 5), area);
        assert_eq!(app.board_scroll, 0);
        // Detail focus: wheel scrolls the detail pane instead.
        app.handle_key(KeyCode::Char('1'));
        assert_eq!(app.focus, Focus::Detail);
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, 100, 5), area);
        assert_eq!(app.detail_scroll, 1);
        assert_eq!(app.board_scroll, 0, "the board does not move");
    }

    #[test]
    fn keys_move_and_scroll_per_focus() {
        let mut app = app_with(vec![
            row(1, "a", TaskState::Received),
            row(2, "a", TaskState::Received),
            row(3, "a", TaskState::Received),
        ]);
        // Board focus: j/k/g/G move the selection.
        app.handle_key(KeyCode::Char('j'));
        assert_eq!(app.selected, 1);
        app.handle_key(KeyCode::Down);
        assert_eq!(app.selected, 2);
        app.handle_key(KeyCode::Char('g'));
        assert_eq!(app.selected, 0);
        app.handle_key(KeyCode::Char('G'));
        assert_eq!(app.selected, 2);
        // Detail focus: j/k scroll, g/G jump top/bottom.
        app.handle_key(KeyCode::Char('1'));
        app.handle_key(KeyCode::Char('j'));
        assert_eq!(app.detail_scroll, 1);
        app.handle_key(KeyCode::Up);
        assert_eq!(app.detail_scroll, 0);
        app.handle_key(KeyCode::Char('j'));
        app.handle_key(KeyCode::Char('G'));
        assert_eq!(app.detail_scroll, u16::MAX);
        app.handle_key(KeyCode::Char('g'));
        assert_eq!(app.detail_scroll, 0);
        // PgUp/PgDn page the focused pane.
        app.handle_key(KeyCode::PageDown);
        assert_eq!(app.detail_scroll, PAGE);
        app.handle_key(KeyCode::PageUp);
        assert_eq!(app.detail_scroll, 0);
    }

    #[test]
    fn f_and_r_walk_their_full_cycles() {
        let mut app = app_with(vec![
            row(1, "zeta", TaskState::Received),
            row(2, "alpha", TaskState::Implementing),
            row(3, "zeta", TaskState::Escalated),
            row(4, "mid", TaskState::Received),
        ]);
        // f: None -> each of the 14 states in STATE_CYCLE order -> None,
        // with refilter() running every step (visible tracks the filter).
        assert_eq!(app.state_filter, None);
        for (i, state) in STATE_CYCLE.iter().enumerate() {
            app.handle_key(KeyCode::Char('f'));
            assert_eq!(app.state_filter, Some(*state), "f step {i}");
            let expected: Vec<usize> = app
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.state == *state)
                .map(|(i, _)| i)
                .collect();
            assert_eq!(app.visible, expected, "f step {i} visible");
        }
        app.handle_key(KeyCode::Char('f'));
        assert_eq!(app.state_filter, None, "the 15th f clears the filter");
        assert_eq!(app.visible.len(), 4);
        // r: None -> each repo sorted+deduped -> None.
        for repo in ["alpha", "mid", "zeta"] {
            app.handle_key(KeyCode::Char('r'));
            assert_eq!(app.repo_filter.as_deref(), Some(repo));
            let expected: Vec<usize> = app
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.repo == repo)
                .map(|(i, _)| i)
                .collect();
            assert_eq!(app.visible, expected, "r {repo} visible");
        }
        app.handle_key(KeyCode::Char('r'));
        assert_eq!(app.repo_filter, None, "the 4th r clears the filter");
        assert_eq!(app.visible.len(), 4);
    }

    #[test]
    fn selection_moves_drag_the_board_scroll() {
        let rows: Vec<TaskRow> = (1..=30).map(|i| row(i, "a", TaskState::Received)).collect();
        let mut app = app_with(rows);
        // G jumps the selection to the bottom: the scroll must follow so
        // the selection stays inside the window (PAGE stand-in).
        app.handle_key(KeyCode::Char('G'));
        assert_eq!(app.selected, 29);
        assert_eq!(app.board_scroll, 29 + 1 - PAGE);
        // Wheeling away is allowed (the view owns the offset), but a
        // selection move back up drags the scroll with it.
        app.board_scroll = 25;
        app.handle_key(KeyCode::Char('k'));
        assert_eq!(app.selected, 28);
        assert_eq!(app.board_scroll, 25, "still inside the window");
        app.board_scroll = 0;
        app.handle_key(KeyCode::Char('k'));
        assert_eq!(app.selected, 27);
        assert_eq!(app.board_scroll, 27 + 1 - PAGE, "scroll dragged up");
    }
}
