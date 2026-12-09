//! The poll thread: the crate's ONLY store access, and it is a read —
//! `Store::all_tasks` every `interval`, snapshots over mpsc into the UI
//! loop. The thread ends when the receiver is dropped (send error); the
//! `Store` handle is `Clone` + `Send` (the connection lives behind
//! `Arc<Mutex<Connection>>`), so the clone crosses the thread boundary.

use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use factory_store::{Store, StoreError, TaskRow};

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

/// Spawn the poller: send one `all_tasks` snapshot immediately, then every
/// `interval` until the receiver drops.
pub fn spawn(
    store: Store,
    tx: mpsc::Sender<Result<Vec<TaskRow>, StoreError>>,
    interval: Duration,
) -> JoinHandle<()> {
    std::thread::spawn(move || loop {
        if tx.send(store.all_tasks()).is_err() {
            break;
        }
        std::thread::sleep(interval);
    })
}
