//! The read-only live task board (`factory tui`): one board pane over
//! `Store::all_tasks`, refreshed by a poll thread every 500 ms
//! (`FACTORY_TUI_POLL_MS` overrides).
//!
//! Zero-write contract: the crate's only store call is `Store::all_tasks`
//! (a read). No mutator is reachable from production code here; the crate
//! receives its `Store` handle from the CLI's existing open path. Detail
//! tabs, mouse, filters, and the help overlay are the follow-up task.

pub mod app;
pub mod board;
pub mod poll;
pub mod theme;

use std::io;
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{self, Event};
use factory_store::Store;

/// Input poll slice between draws: a key is picked up within this window
/// and every loop pass drains the poll thread's channel.
const TICK: Duration = Duration::from_millis(50);

/// Run the board until `q` (or the poll thread dies). Terminal setup and
/// teardown wrap every exit path: `try_init` installs the restore-on-panic
/// hook, and `restore` runs after the loop on normal and error exits.
pub fn run(store: Store) -> io::Result<()> {
    let mut terminal = ratatui::try_init()?;
    let outcome = run_loop(&mut terminal, store);
    ratatui::restore();
    outcome
}

fn run_loop(terminal: &mut ratatui::DefaultTerminal, store: Store) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    let poller = poll::spawn(store, tx, poll::interval());
    let mut app = app::App::default();
    let outcome = loop {
        terminal.draw(|f| board::draw(f, &app))?;
        if app.quit {
            break Ok(());
        }
        if event::poll(TICK).unwrap_or(false) {
            if let Ok(Event::Key(key)) = event::read() {
                app.handle_key(key.code);
            }
        }
        match rx.try_recv() {
            Ok(Ok(rows)) => app.set_rows(rows),
            Ok(Err(e)) => app.set_error(e.to_string()),
            Err(mpsc::TryRecvError::Empty) => {}
            // The poll thread ends only when the receiver drops or it
            // panicked; either way there is nothing left to refresh.
            Err(mpsc::TryRecvError::Disconnected) => break Ok(()),
        }
    };
    drop(rx);
    let _ = poller.join();
    outcome
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Duration;

    use crossterm::event::KeyCode;
    use factory_core::event::TaskEvent;
    use factory_core::state::TaskState;
    use factory_store::{Store, TaskRow};
    use ratatui::{backend::TestBackend, Terminal};

    use crate::{app::App, board, poll};

    /// Throwaway db with a unique name; no state shared between tests
    /// (the factory-store TempDb pattern: file + `-wal` + `-shm` removed).
    struct TempDb(PathBuf);

    impl TempDb {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "factory-tui-test-{tag}-{}-{nanos}-{}.sqlite3",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_file(&path);
            TempDb(path)
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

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

    /// Render the board once and return the whole buffer as text.
    fn rendered(terminal: &mut Terminal<TestBackend>, app: &App) -> String {
        let frame = terminal.draw(|f| board::draw(f, app)).expect("draw");
        frame.buffer.content().iter().map(|c| c.symbol()).collect()
    }

    #[test]
    fn board_renders() {
        let mut app = App::default();
        app.set_rows(vec![
            row(41, "discordmod", TaskState::Implementing),
            TaskRow {
                id: 42,
                repo: "widgetry".to_string(),
                state: TaskState::Merged,
                pr_url: Some("https://x.dev/pr/7".to_string()),
                tier: Some("Tier2".to_string()),
                lease_owner: Some("worker-1".to_string()),
                lease_expires_at: Some("2026-12-08T00:00:00Z".to_string()),
            },
        ]);
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).expect("test backend");
        let text = rendered(&mut terminal, &app);
        for expected in [
            "id",
            "repo",
            "state",
            "tier",
            "pr",
            "lease",
            "41",
            "discordmod",
            "Implementing",
            "42",
            "widgetry",
            "Merged",
            "Tier2",
            "x.dev/pr/7",
            "worker-1",
        ] {
            assert!(
                text.contains(expected),
                "board missing {expected:?}:\n{text:?}"
            );
        }
    }

    #[test]
    fn zero_write() {
        let db = TempDb::new("zero-write");
        let store = Store::open(&db.0).expect("open store");
        // Seed with create_task + record ONLY (the task contract).
        let id = store
            .create_task("seed prompt", "discordmod")
            .expect("create_task");
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".to_string(),
                },
                "tui-test:planning",
            )
            .expect("record");
        let events_before = store.replay(id).expect("replay").len();
        let state_before = store.project(id).expect("project").state;

        // The render loop: snapshot -> set_rows -> draw -> key, N ticks.
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).expect("test backend");
        let mut app = App::default();
        for tick in 0..10 {
            app.set_rows(store.all_tasks().expect("all_tasks"));
            let _text = rendered(&mut terminal, &app);
            match tick % 5 {
                0 => app.handle_key(KeyCode::Char('j')),
                1 => app.handle_key(KeyCode::Char('k')),
                2 => app.handle_key(KeyCode::Char('g')),
                3 => app.handle_key(KeyCode::Char('G')),
                // Unbound keys must be inert — including on the quit path.
                _ => app.handle_key(KeyCode::Char('x')),
            }
        }
        assert!(!app.quit, "an unbound key must never quit");

        // The poll thread's read path once, end to end: spawn -> snapshot
        // arrives -> the thread ends when the receiver drops.
        let (tx, rx) = mpsc::channel();
        let poller = poll::spawn(store.clone(), tx, Duration::from_millis(1));
        let rows = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("poll snapshot")
            .expect("snapshot ok");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        drop(rx);
        let _ = poller.join();

        assert_eq!(store.replay(id).expect("replay").len(), events_before);
        assert_eq!(store.project(id).expect("project").state, state_before);
    }
}
