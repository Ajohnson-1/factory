//! The read-only live task board (`factory tui`): a board pane over
//! `Store::all_tasks` plus six per-task detail tabs (Overview, Events,
//! Escalation, Findings, Runs, Plan), refreshed by a poll
//! thread every 500 ms (`FACTORY_TUI_POLL_MS` overrides). Keyboard
//! (j/k/g/G/arrows/PgUp/PgDn, Enter/Tab focus, 1-6 tabs, f/r filters,
//! `/` search, `?` help, `q`/Ctrl-C quit) and mouse (click row/tab,
//! double-click opens detail, wheel scrolls the focused pane) both drive
//! it. Ctrl-C quits from every mode: crossterm's raw mode clears ISIG, so
//! the byte arrives as a key, never as SIGINT.
//!
//! Zero-write contract: the crate's only store calls are reads —
//! `all_tasks`, `project`, `replay`, `latest_escalation`,
//! `escalations_for`, `findings_all`, `verdicts_for`, `runs_for`,
//! `unfinished_runs`, `usage`, `latest_head`, `ci_rollup`,
//! `approved_plan_version`, `latest_unapproved_plan`. No mutator is
//! reachable from production code here; the crate receives its `Store`
//! handle from the CLI's existing open path. The action bar renders the
//! offered verbs disabled — execution lands in the follow-up task.

pub mod actions;
pub mod app;
pub mod board;
pub mod detail;
pub mod layout;
pub mod md;
pub mod poll;
pub mod tabs;
pub mod theme;

use std::io;
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{self, Event};
use factory_store::Store;
use ratatui::{layout::Rect, widgets::Paragraph, Frame};

/// Input poll slice between draws: a key is picked up within this window
/// and every loop pass drains the poll thread's channel.
const TICK: Duration = Duration::from_millis(50);

/// Run the board until `q` (or the poll thread dies). Terminal setup and
/// teardown wrap every exit path: `try_init` installs the restore-on-panic
/// hook, mouse capture is enabled before the loop and disabled (error
/// ignored) after it, and `restore` runs on normal and error exits.
pub fn run(store: Store) -> io::Result<()> {
    let mut terminal = ratatui::try_init()?;
    let outcome = run_loop(&mut terminal, store);
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
    ratatui::restore();
    outcome
}

fn run_loop(terminal: &mut ratatui::DefaultTerminal, store: Store) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    let (sel_tx, sel_rx) = mpsc::channel::<Option<u64>>();
    let poller = poll::spawn(store, tx, sel_rx, poll::interval());
    let mut app = app::App::default();
    // Mouse capture ON for the whole loop; `run` disables it after.
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture);
    let outcome = loop {
        terminal.draw(|f| draw(f, &app))?;
        if app.quit {
            break Ok(());
        }
        if event::poll(TICK).unwrap_or(false) {
            match event::read() {
                Ok(Event::Key(key)) => app.handle_key_event(key),
                Ok(Event::Mouse(m)) => {
                    let size = terminal.size()?;
                    app.handle_mouse(m, Rect::new(0, 0, size.width, size.height));
                }
                _ => {}
            }
        }
        // Tell the poller which task's detail to load next tick.
        let _ = sel_tx.send(app.selected_task_id());
        match rx.try_recv() {
            Ok(snap) => {
                if let Some(error) = snap.error {
                    // First error verbatim; the last good rows stay up.
                    app.set_error(Some(error));
                } else {
                    app.set_error(None);
                    app.set_snapshot(snap.rows, snap.detail);
                }
            }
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

/// The whole screen: header line, board pane, detail pane (tab bar +
/// content), action bar, and — when `?` is open — the help overlay last.
fn draw(f: &mut Frame, app: &app::App) {
    let areas = layout::areas(f.area());
    f.render_widget(Paragraph::new(header_text(app)), areas.header);
    board::draw(f, areas.board, app);
    tabs::draw(f, areas.detail, app);
    tabs::draw_action_bar(f, areas.actions, app);
    if app.help {
        tabs::draw_help(f, f.area());
    }
}

fn header_text(app: &app::App) -> String {
    let focus = match app.focus {
        app::Focus::Board => "board",
        app::Focus::Detail => "detail",
    };
    format!(
        "factory tui — poll {}ms — {} of {} tasks — focus: {focus} — ? help",
        poll::interval().as_millis(),
        app.visible.len(),
        app.rows.len()
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use factory_core::event::TaskEvent;
    use factory_core::state::TaskState;
    use factory_core::tier::RiskTier;
    use factory_store::{Store, TaskRow};
    use ratatui::{backend::TestBackend, Terminal};

    use crate::{app::App, detail, layout, poll};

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

    fn mouse(kind: MouseEventKind, col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: col,
            row,
            modifiers: KeyModifiers::empty(),
        }
    }

    /// Render the whole screen once and return the whole buffer as text.
    fn rendered(terminal: &mut Terminal<TestBackend>, app: &App) -> String {
        let frame = terminal.draw(|f| crate::draw(f, app)).expect("draw");
        frame.buffer.content().iter().map(|c| c.symbol()).collect()
    }

    #[test]
    fn board_renders() {
        let mut app = App::default();
        app.set_snapshot(
            vec![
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
            ],
            None,
        );
        // The board pane is 40% of the screen; 1a's fixed column widths
        // (61 cols + the flexible pr) need room to render in full.
        let mut terminal = Terminal::new(TestBackend::new(240, 12)).expect("test backend");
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
            // The 1b chrome: header, filter strip, action bar.
            "factory tui",
            "no filters",
            "actions:",
            "actions land in Task 2",
        ] {
            assert!(
                text.contains(expected),
                "board missing {expected:?}:\n{text:?}"
            );
        }
    }

    #[test]
    fn board_view_rolls_with_scroll_not_selection() {
        let rows: Vec<TaskRow> = (1..=15)
            .map(|i| row(i, "repo-a", TaskState::Received))
            .collect();
        let mut app = App::default();
        app.set_snapshot(rows, None);
        app.board_scroll = 5; // The selection stays on row 0.
        let area = ratatui::layout::Rect::new(0, 0, 160, 24);
        let a = layout::areas(area);
        let mut terminal = Terminal::new(TestBackend::new(160, 24)).expect("test backend");
        // The board pane's FIRST data row must be visible[5] (id 6):
        // TableState carries no selection, so ratatui honors board_scroll
        // exactly. Before the fix-batch change, TableState::select(Some(0))
        // pinned the rendered window to the selection and froze wheel/PgDn
        // board scrolling (and desynced board_row_at's click mapping).
        let mut first_id = String::new();
        terminal
            .draw(|f| {
                crate::draw(f, &app);
                first_id = f.buffer_mut()[(a.board.x + 1, a.board.y + 2)]
                    .symbol()
                    .to_string();
            })
            .expect("draw");
        assert_eq!(
            first_id, "6",
            "the view starts at board_scroll, not the selection"
        );
        // The selection renders through the row's OWN style (REVERSED),
        // on the selected row only.
        app.board_scroll = 0;
        let mut highlighted = [false; 2];
        terminal
            .draw(|f| {
                crate::draw(f, &app);
                for (slot, flag) in highlighted.iter_mut().enumerate() {
                    let y = a.board.y + 2 + slot as u16;
                    *flag = f.buffer_mut()[(a.board.x + 1, y)]
                        .style()
                        .add_modifier
                        .contains(ratatui::style::Modifier::REVERSED);
                }
            })
            .expect("draw");
        assert!(highlighted[0], "the selected row carries the highlight");
        assert!(!highlighted[1], "only the selected row is highlighted");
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

        // The render loop: snapshot -> set_snapshot -> draw -> key/mouse,
        // N ticks across the whole 1b key vocabulary. `q` is NEVER sent:
        // an unbound key must stay inert, and the quit path is not part of
        // what a render pass may touch.
        let mut terminal = Terminal::new(TestBackend::new(100, 14)).expect("test backend");
        let mut app = App::default();
        for tick in 0..18 {
            app.set_snapshot(store.all_tasks().expect("all_tasks"), None);
            let _text = rendered(&mut terminal, &app);
            let code = match tick % 18 {
                0 => KeyCode::Char('j'),
                1 => KeyCode::Char('k'),
                2 => KeyCode::Char('g'),
                3 => KeyCode::Char('G'),
                4 => KeyCode::Char('f'),
                5 => KeyCode::Char('r'),
                6 => KeyCode::Char('/'),
                // Typed into the search input (mode-aware, still inert).
                7 => KeyCode::Char('z'),
                8 => KeyCode::Esc,
                9 => KeyCode::Char('?'),
                10 => KeyCode::Char('?'),
                11 => KeyCode::Char('1'),
                12 => KeyCode::Char('5'),
                13 => KeyCode::Enter,
                14 => KeyCode::Tab,
                15 => KeyCode::PageDown,
                16 => KeyCode::PageUp,
                // Unbound keys must be inert.
                _ => KeyCode::Char('x'),
            };
            app.handle_key(code);
        }
        assert!(!app.quit, "an unbound key must never quit");

        // The mouse vocabulary: click, double-click, wheel.
        let area = ratatui::layout::Rect::new(0, 0, 100, 14);
        let a = layout::areas(area);
        let y = a.board.y + 2; // first data row
        app.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), a.board.x + 2, y),
            area,
        );
        app.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), a.board.x + 2, y),
            area,
        );
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, a.board.x + 2, y), area);
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, a.board.x + 2, y), area);
        let _text = rendered(&mut terminal, &app);
        assert!(!app.quit, "mouse input must never quit");

        // The poll thread's read path once, end to end: spawn -> snapshot
        // arrives -> the thread ends when the receiver drops.
        let (tx, rx) = mpsc::channel();
        let (sel_tx, sel_rx) = mpsc::channel::<Option<u64>>();
        let poller = poll::spawn(store.clone(), tx, sel_rx, Duration::from_millis(1));
        let _ = sel_tx.send(Some(id));
        let snap = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("poll snapshot");
        assert!(snap.error.is_none(), "snapshot error: {:?}", snap.error);
        assert_eq!(snap.rows.len(), 1);
        assert_eq!(snap.rows[0].id, id);
        // The detail bundle rode along for the selected id.
        let detail = snap.detail.expect("detail for the selected id");
        assert_eq!(detail.task_id, id);
        assert!(!detail.events.is_empty());
        drop(rx);
        let _ = poller.join();

        assert_eq!(store.replay(id).expect("replay").len(), events_before);
        assert_eq!(store.project(id).expect("project").state, state_before);
    }

    #[test]
    fn escalation_tab_renders_packet_verbatim() {
        let db = TempDb::new("escalation-verbatim");
        let store = Store::open(&db.0).expect("open store");
        let id = store
            .create_task("seed prompt", "discordmod")
            .expect("create_task");
        // A packet with the shapes that must survive byte-identically:
        // blank lines, leading whitespace, doubled quotes, an em dash,
        // trailing spaces, a long line. (Width-1 printable characters
        // only — ratatui's width model owns terminal rendering; the
        // store round-trip below is the raw-bytes guarantee.)
        let packet = "## Escalation: pr_closed_unmerged\n\nTask 4 stopped with the PR closed unmerged.\n\n- reason: loop cap reached\n  detail: \"line with \"\"quotes\"\" and trailing  \"\naccent: — é è\nlast line";
        store
            .write_escalation(id, "pr_closed_unmerged", packet)
            .expect("write_escalation");
        // The store hands the exact bytes back.
        let stored = store
            .latest_escalation(id)
            .expect("latest_escalation")
            .expect("packet");
        assert_eq!(stored, packet, "write_escalation must round-trip bytes");

        let detail = detail::load(&store, id, "discordmod").expect("load");
        let mut app = App::default();
        app.set_snapshot(store.all_tasks().expect("all_tasks"), Some(detail));
        app.tab = 2; // Escalation
        let mut terminal = Terminal::new(TestBackend::new(160, 24)).expect("test backend");
        let text = rendered(&mut terminal, &app);
        // Every stored line, byte-identical, in the buffer.
        for line in packet.split('\n') {
            assert!(
                text.contains(line),
                "escalation tab missing verbatim line {line:?}:\n{text:?}"
            );
        }
        // The history line: reason + first summary line.
        assert!(text.contains("pr_closed_unmerged: ## Escalation: pr_closed_unmerged"));
        // And the read is still read-only: nothing above appended events.
        assert_eq!(store.replay(id).expect("replay").len(), 1);
    }

    #[test]
    fn wal_refresh_two_handles() {
        let db = TempDb::new("wal-refresh");
        let writer = Store::open(&db.0).expect("open writer");
        let reader = Store::open(&db.0).expect("open reader");
        let id = writer
            .create_task("seed prompt", "discordmod")
            .expect("create_task");
        // Drive the task to Escalated through legal events ONLY (the
        // fixture contract: create_task + record, no heavy fixtures):
        // Received -> Planning -> AwaitingPlanApproval -> Approved ->
        // Implementing -> Escalated{LoopCap}.
        writer
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".to_string(),
                },
                "tui-test:planning",
            )
            .expect("record planning");
        writer
            .record(
                id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h1".to_string(),
                    tier: RiskTier::Tier2,
                },
                "tui-test:plan-gen",
            )
            .expect("record plan");
        writer
            .record(
                id,
                &TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".to_string(),
                },
                "tui-test:approve",
            )
            .expect("record approve");
        writer
            .record(
                id,
                &TaskEvent::ImplementationStarted {
                    run_id: "r2".to_string(),
                },
                "tui-test:impl",
            )
            .expect("record impl");

        // The reader polls from its OWN handle: the writer's commits must
        // show up in the reader's snapshots (WAL + busy_timeout).
        let (tx, rx) = mpsc::channel();
        let (sel_tx, sel_rx) = mpsc::channel::<Option<u64>>();
        let poller = poll::spawn(reader.clone(), tx, sel_rx, Duration::from_millis(1));
        let _ = sel_tx.send(Some(id));
        writer
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: factory_core::event::EscalationReason::LoopCap,
                },
                "tui-test:escalated",
            )
            .expect("record escalated");

        // Wait for a snapshot reflecting BOTH the row state and the detail
        // projection — within the timeout, not immediately (the writer may
        // commit before or after the first poll tick).
        let mut app = App::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = false;
        while Instant::now() < deadline {
            let snap = rx
                .recv_timeout(Duration::from_millis(200))
                .expect("snapshot within timeout");
            assert!(snap.error.is_none(), "snapshot error: {:?}", snap.error);
            app.set_snapshot(snap.rows, snap.detail);
            let _ = sel_tx.send(Some(id));
            if app.selected_task_id() == Some(id) {
                let row_state = app.selected_row().map(|r| r.state);
                let detail_state = app
                    .detail
                    .as_ref()
                    .and_then(|d| d.projection.as_ref())
                    .map(|p| p.state);
                if row_state == Some(TaskState::Escalated)
                    && detail_state == Some(TaskState::Escalated)
                {
                    seen = true;
                    break;
                }
            }
        }
        assert!(
            seen,
            "the reader snapshot never reflected the writer's Escalated event"
        );
        // The detail bundle carries the full timeline too.
        let events = app.detail.as_ref().map(|d| d.events.len()).unwrap_or(0);
        assert!(events >= 6, "detail timeline too short: {events}");
        drop(rx);
        let _ = poller.join();
    }
}
