//! UI state for the board pane: the latest snapshot rows, the selected
//! row, the quit flag, and the last store error. Pure data + key handling;
//! no IO, no store.

use crossterm::event::KeyCode;
use factory_store::TaskRow;

#[derive(Default)]
pub struct App {
    pub(crate) rows: Vec<TaskRow>,
    pub(crate) selected: usize,
    pub(crate) quit: bool,
    pub(crate) error: Option<String>,
}

impl App {
    /// Install a fresh snapshot and keep the selection in range (rows only
    /// grow — ids are monotonic — but the clamp keeps the invariant total).
    pub fn set_rows(&mut self, rows: Vec<TaskRow>) {
        self.rows = rows;
        let last = self.rows.len().saturating_sub(1);
        if self.selected > last {
            self.selected = last;
        }
    }

    pub fn set_error(&mut self, error: String) {
        self.error = Some(error);
    }

    /// j/k/g/G move the selection, q quits; nothing else is bound (1a).
    pub fn handle_key(&mut self, code: KeyCode) {
        let last = self.rows.len().saturating_sub(1);
        match code {
            KeyCode::Char('j') => self.selected = (self.selected + 1).min(last),
            KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Char('g') => self.selected = 0,
            KeyCode::Char('G') => self.selected = last,
            KeyCode::Char('q') => self.quit = true,
            _ => {}
        }
    }
}
