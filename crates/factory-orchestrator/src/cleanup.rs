//! The housekeeping sweep (12A §11): the daemon's host-hygiene step and
//! the `factory cleanup` verb. The docker mechanics live in
//! [`factory_exec::cleanup`]; this module supplies the part only the
//! store can answer — which RUNNING task container is still in use —
//! and the report printing both callers share.
//!
//! The verdict on a running `factory-task*` container, mechanically:
//!
//! - name carries no task id, or no task row in this store → KEEP. The
//!   sweep's authority is this store; a container it cannot trace to a
//!   task (another store's launch, a hand-made container) is not
//!   proven debris.
//! - task row terminal (`Merged`/`Cancelled`/`Rejected`) → REMOVE. The
//!   task is over; a container still running for it is an orphan by
//!   definition (the cancel/crash removals missed it, or the daemon
//!   died before they ran).
//! - task active + live lease → KEEP. Someone is driving it (§5).
//! - task active + no live lease → REMOVE. The drive that launched it
//!   is dead and the lease that would have proven otherwise expired;
//!   recovery re-dispatches under a fresh attempt and container name.
//!
//! Lease liveness is the restart gate's predicate
//! ([`lease_live`], moved out of `worker.rs` so the gate and the sweep
//! read ONE definition): unreadable expiry is LIVE, never dead — the
//! sweep takes the side that cannot destroy work.

use std::collections::HashMap;
use std::io::Write;

use chrono::{DateTime, Utc};

use factory_exec::cleanup::{self, RunningDisposition, SweepReport};
use factory_store::{Store, StoreError, TaskRow};

#[derive(Debug, thiserror::Error)]
pub enum SweepError {
    #[error("store: {0}")]
    Store(#[from] StoreError),
    #[error("docker: {0}")]
    Exec(#[from] factory_exec::ExecError),
    #[error("output: {0}")]
    Io(#[from] std::io::Error),
}

/// One row's lease liveness (12A §5 semantics — the restart gate's
/// predicate, moved here so the gate and the sweep share a single
/// definition). LIVE when the row has an owner and an expiry that is
/// not provably in the past. Timestamps are parsed, not string-compared
/// (12A §5: `to_rfc3339` prints seconds or nanoseconds depending on the
/// clock's sub-second digits). An expiry that cannot be read counts as
/// LIVE, not dead: the store only writes `to_rfc3339`, so this fires on
/// tampering or corruption alone, and the sweep — like the restart gate —
/// takes the side that cannot destroy work.
pub fn lease_live(row: &TaskRow, now: DateTime<Utc>) -> bool {
    match (&row.lease_owner, row.lease_expires_at.as_deref()) {
        // No owner: nobody holds it and `claim` may steal it (12A §5).
        (None, _) => false,
        // An owner with no expiry at all is not a state the store writes
        // (`claim` and `release` set or clear the pair together), and there
        // is no timestamp that could prove it dead — so it holds.
        (Some(_), None) => true,
        (Some(_), Some(at)) => match DateTime::parse_from_rfc3339(at) {
            Ok(at) => at.with_timezone(&Utc) > now,
            // Unreadable is not proof of death: see the doc above.
            Err(_) => true,
        },
    }
}

/// The verdict on one RUNNING task-namespace container, from the task
/// rows of this store.
pub fn running_disposition(
    name: &str,
    rows: &HashMap<u64, &TaskRow>,
    now: DateTime<Utc>,
) -> RunningDisposition {
    let Some(task_id) = cleanup::task_container_id(name) else {
        return RunningDisposition::Keep("name carries no task id");
    };
    let Some(row) = rows.get(&task_id) else {
        return RunningDisposition::Keep("no task row in this store — left alone");
    };
    if row.state.is_terminal() {
        return RunningDisposition::Remove("task is terminal");
    }
    if lease_live(row, now) {
        return RunningDisposition::Keep("live lease — in flight");
    }
    RunningDisposition::Remove("task active but no live lease — orphan of a dead drive")
}

/// One sweep pass: read the store, decide every running task container,
/// hand the verdicts to [`factory_exec::cleanup::sweep`], print the
/// report. Both callers (the daemon's throttled housekeeping step and
/// `factory cleanup`) go through here, so the two surfaces can never
/// drift into different rules.
pub fn sweep(
    store: &Store,
    prune_build_cache: bool,
    out: &mut impl Write,
) -> Result<SweepReport, SweepError> {
    let rows = store.all_tasks()?;
    let now = Utc::now();
    let map: HashMap<u64, &TaskRow> = rows.iter().map(|r| (r.id, r)).collect();
    let report = cleanup::sweep(
        |name| running_disposition(name, &map, now),
        prune_build_cache,
    )?;
    print_sweep(&report, out)?;
    Ok(report)
}

/// The daemon-voice report. An idle pass (nothing removed, nothing kept,
/// nothing reclaimed) prints nothing — the same quiet discipline as the
/// checkout sync: the log carries signal, not heartbeats.
pub fn print_sweep(report: &SweepReport, out: &mut impl Write) -> Result<(), std::io::Error> {
    for (name, reason) in &report.removed {
        writeln!(out, "cleanup: removed container {name} ({reason})")?;
    }
    for (name, reason) in &report.kept {
        writeln!(out, "cleanup: kept running container {name} ({reason})")?;
    }
    if let Some(line) = &report.images_pruned {
        writeln!(out, "cleanup: dangling images pruned — {line}")?;
    }
    if let Some(line) = &report.build_cache_pruned {
        writeln!(out, "cleanup: build cache pruned — {line}")?;
    }
    for e in &report.errors {
        writeln!(out, "cleanup: ERROR {e}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::event::TaskEvent;
    use factory_core::state::TaskState;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Temp SQLite file, same shape as the store crate's test harness:
    /// unique per test, removed on drop.
    struct TempDb(std::path::PathBuf);
    impl TempDb {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "factory-cleanup-test-{tag}-{}-{}.sqlite3",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_file(&path);
            TempDb(path)
        }
        fn open(&self) -> Store {
            Store::open(&self.0).expect("open store")
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    fn row(id: u64, state: TaskState, owner: Option<&str>, expires: Option<&str>) -> TaskRow {
        TaskRow {
            id,
            repo: "discordmod".into(),
            state,
            pr_url: None,
            tier: None,
            lease_owner: owner.map(String::from),
            lease_expires_at: expires.map(String::from),
        }
    }

    fn map_of(rows: &[TaskRow]) -> HashMap<u64, &TaskRow> {
        rows.iter().map(|r| (r.id, r)).collect()
    }

    #[test]
    fn lease_live_matches_the_restart_gate_predicate() {
        let now = Utc::now();
        let future = (now + chrono::TimeDelta::try_seconds(300).expect("300s")).to_rfc3339();
        let past = (now - chrono::TimeDelta::try_seconds(300).expect("300s")).to_rfc3339();
        assert!(!lease_live(
            &row(1, TaskState::Implementing, None, None),
            now
        ));
        assert!(!lease_live(
            &row(1, TaskState::Implementing, None, Some(&future)),
            now
        ));
        assert!(lease_live(
            &row(1, TaskState::Implementing, Some("d"), Some(&future)),
            now
        ));
        assert!(!lease_live(
            &row(1, TaskState::Implementing, Some("d"), Some(&past)),
            now
        ));
        // The corruption shapes the gate already pins: unreadable or
        // missing expiry is LIVE, never dead (12A §5).
        assert!(lease_live(
            &row(
                1,
                TaskState::Implementing,
                Some("d"),
                Some("not-a-timestamp")
            ),
            now
        ));
        assert!(lease_live(
            &row(1, TaskState::Implementing, Some("d"), None),
            now
        ));
    }

    #[test]
    fn disposition_reads_the_store() {
        let db = TempDb::new("disposition");
        let store = db.open();
        // Task 1: active, no lease (the half-submitted shape).
        let t1 = store.create_task("fix X", "discordmod").expect("create");
        assert_eq!(t1, 1);
        // Task 2: active, live lease.
        let t2 = store.create_task("fix Y", "discordmod").expect("create");
        store.claim(t2, "daemon-peer", 60).expect("claim");
        // Task 3: terminal.
        let t3 = store.create_task("fix Z", "discordmod").expect("create");
        store
            .record(t3, &TaskEvent::CancelRequested, &format!("cancel:{t3}"))
            .expect("cancel");

        let now = Utc::now();
        let rows = store.all_tasks().expect("rows");
        let map = map_of(&rows);
        assert_eq!(
            rows.iter().find(|r| r.id == t3).unwrap().state,
            TaskState::Cancelled
        );

        // Active + no lease: orphan — the drive that launched it is dead.
        assert_eq!(
            running_disposition("factory-task1-implementer-1", &map, now),
            RunningDisposition::Remove("task active but no live lease — orphan of a dead drive")
        );
        // Active + live lease: in flight, keep.
        assert_eq!(
            running_disposition("factory-task2-implementer-1", &map, now),
            RunningDisposition::Keep("live lease — in flight")
        );
        // Terminal task: orphan by definition, even with a lease (the
        // terminal guard fires first — a cancelled task's lease is moot).
        assert_eq!(
            running_disposition("factory-task3-check1", &map, now),
            RunningDisposition::Remove("task is terminal")
        );
        // No task row in this store: not proven debris (another store's
        // launch), keep.
        assert_eq!(
            running_disposition("factory-task99-implementer-1", &map, now),
            RunningDisposition::Keep("no task row in this store — left alone")
        );
        // Name carries no task id: keep, never guessed at.
        assert_eq!(
            running_disposition("factory-task-net", &map, now),
            RunningDisposition::Keep("name carries no task id")
        );
    }

    #[test]
    fn a_released_lease_flips_the_container_to_orphan() {
        let db = TempDb::new("released");
        let store = db.open();
        let t = store.create_task("fix X", "discordmod").expect("create");
        store.claim(t, "daemon-peer", 60).expect("claim");
        let now = Utc::now();
        let rows = store.all_tasks().expect("rows");
        assert_eq!(
            running_disposition(
                &format!("factory-task{t}-implementer-1"),
                &map_of(&rows),
                now
            ),
            RunningDisposition::Keep("live lease — in flight")
        );
        // The drive died: the lease is released (or expires); the
        // container it left running is now provably an orphan.
        store.release_lease(t).expect("release");
        let rows = store.all_tasks().expect("rows");
        assert_eq!(
            running_disposition(
                &format!("factory-task{t}-implementer-1"),
                &map_of(&rows),
                now
            ),
            RunningDisposition::Remove("task active but no live lease — orphan of a dead drive")
        );
    }

    #[test]
    fn the_report_prints_removals_keeps_and_errors() {
        let mut out = Vec::new();
        let report = SweepReport {
            removed: vec![(
                "factory-task1-implementer-1".to_string(),
                "task is terminal".to_string(),
            )],
            kept: vec![("factory-task2-check1".to_string(), "live lease — in flight")],
            images_pruned: Some("Total reclaimed space: 1.95GB".to_string()),
            build_cache_pruned: None,
            errors: vec!["rm factory-task3-check1: docker failed: boom".to_string()],
        };
        print_sweep(&report, &mut out).expect("print");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text
            .contains("cleanup: removed container factory-task1-implementer-1 (task is terminal)"));
        assert!(text.contains(
            "cleanup: kept running container factory-task2-check1 (live lease — in flight)"
        ));
        assert!(text.contains("cleanup: dangling images pruned — Total reclaimed space: 1.95GB"));
        assert!(text.contains("cleanup: ERROR rm factory-task3-check1: docker failed: boom"));
        // An idle pass prints nothing.
        let mut quiet = Vec::new();
        print_sweep(&SweepReport::default(), &mut quiet).expect("print");
        assert!(quiet.is_empty());
    }
}
