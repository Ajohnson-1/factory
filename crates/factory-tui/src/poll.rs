//! The poll thread: the crate's store access, and it is READS ONLY —
//! `all_tasks` plus the selected task's `detail::load` bundle, every
//! `interval`, snapshots over mpsc into the UI loop. Each tick takes the
//! LATEST selection from `sel_rx` (non-blocking) so a stale id never pins
//! the detail pane. The thread ends when the receiver drops (send error);
//! the `Store` handle is `Clone` + `Send` (the connection lives behind
//! `Arc<Mutex<Connection>>`), so the clone crosses the thread boundary.

use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use factory_store::{Store, TaskRow};

use crate::detail::{self, DetailData};

/// Default poll cadence; `FACTORY_TUI_POLL_MS` overrides it (an
/// unparseable value falls back to this).
pub const DEFAULT_POLL_MS: u64 = 500;

/// The poll interval: `FACTORY_TUI_POLL_MS` in whole milliseconds when it
/// parses, else [`DEFAULT_POLL_MS`].
pub fn interval() -> Duration {
    let ms = std::env::var("FACTORY_TUI_POLL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_POLL_MS);
    Duration::from_millis(ms)
}

/// One poll result: the board rows, the selected task's detail bundle, and
/// the read error VERBATIM when a read failed (rows empty, detail none —
/// the UI keeps its last good rows and shows the error strip).
pub struct Snapshot {
    pub rows: Vec<TaskRow>,
    pub detail: Option<DetailData>,
    pub error: Option<String>,
}

/// Spawn the poller: every `interval`, read `all_tasks` + `detail::load`
/// for the latest selected id and send a [`Snapshot`]; the first send
/// happens immediately. The thread ends when the receiver drops.
pub fn spawn(
    store: Store,
    tx: mpsc::Sender<Snapshot>,
    sel_rx: mpsc::Receiver<Option<u64>>,
    interval: Duration,
) -> JoinHandle<()> {
    std::thread::spawn(move || loop {
        // Latest selection wins; drain so a stale id never pins detail.
        let mut selected: Option<u64> = None;
        while let Ok(id) = sel_rx.try_recv() {
            selected = id;
        }
        let snap = match store.all_tasks() {
            Ok(rows) => {
                let detail = selected.and_then(|id| {
                    let repo = rows
                        .iter()
                        .find(|r| r.id == id)
                        .map(|r| r.repo.as_str())
                        .unwrap_or("");
                    detail::load(&store, id, repo).ok()
                });
                Snapshot {
                    rows,
                    detail,
                    error: None,
                }
            }
            Err(e) => Snapshot {
                rows: Vec::new(),
                detail: None,
                error: Some(e.to_string()),
            },
        };
        if tx.send(snap).is_err() {
            break;
        }
        std::thread::sleep(interval);
    })
}
