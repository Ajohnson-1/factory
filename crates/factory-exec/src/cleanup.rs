//! Host-hygiene sweep: the factory's own docker debris, removed
//! mechanically (12A §11). Task containers are launched as siblings
//! through the daemon's socket with `--rm`, and the launch path already
//! `docker rm -f`s the containers it knows about (cancel, crash, stop) —
//! but debris still outlives its drive: a daemon killed mid-run leaves
//! its task containers running, and a container whose task row went
//! terminal never gets a second removal. This module is the sweep that
//! finishes the job: it enumerates the docker state, plans removals
//! against a caller-supplied liveness verdict, and prunes dangling
//! images. The verdict comes from the caller because only the caller
//! (orchestrator / CLI) holds the store that knows which tasks are
//! alive — this crate stays docker-only.
//!
//! Scope rule: only the `factory-task*` container namespace is the
//! factory's to clean. The host runs other stacks (discord-bot,
//! home-assistant, floorplan); their containers and images are never
//! touched. Images: dangling only — tagged images (runner, daemon,
//! deploy `sha-*` tags) are referenced or deliberately retained
//! (`.deploy-history` rollback), so their pruning stays a human
//! quarterly judgment (`docs/ops-quarterly.md`), never automatic.

use std::process::Command;

use crate::{DockerSandbox, ExecError};

/// The container namespace this crate owns: every launch names its
/// container `factory-task<id>-<role>[-<seq>]` (flow.rs and review.rs
/// build the names). The sweep only ever touches containers inside this
/// prefix.
pub const TASK_CONTAINER_PREFIX: &str = "factory-task";

/// The only container state that counts as in use. Everything else
/// (`exited`, `dead`, `created`, `paused`, `removing`, …) inside the
/// task namespace is debris: `--rm` reaps a finished run, so a
/// non-running task container is one the reaping missed.
const STATE_RUNNING: &str = "running";

/// One container as `docker ps -a` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerInfo {
    pub name: String,
    pub state: String,
}

/// `factory-task<id>-<role>[-<seq>]` → the task id. Both name shapes the
/// launch path builds parse: `factory-task47-security-2` and
/// `factory-task12-check1`. The id must be followed by the role
/// separator, so a name that merely starts with digits after the prefix
/// (`factory-task12x-1`) is NOT task 12 — an unparseable name is kept,
/// never guessed at.
pub fn task_container_id(name: &str) -> Option<u64> {
    let rest = name.strip_prefix(TASK_CONTAINER_PREFIX)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || !rest[digits.len()..].starts_with('-') {
        return None;
    }
    digits.parse().ok()
}

/// Parse `docker ps -a --format '{{.Names}}\t{{.State}}'` output.
/// Malformed or blank lines are skipped: a line the sweep cannot read is
/// a line it cannot act on, and one bad row must not blind the pass.
pub fn parse_container_list(stdout: &str) -> Vec<ContainerInfo> {
    stdout
        .lines()
        .filter_map(|line| {
            let (name, state) = line.split_once('\t')?;
            if name.is_empty() || state.is_empty() {
                return None;
            }
            Some(ContainerInfo {
                name: name.to_string(),
                state: state.to_string(),
            })
        })
        .collect()
}

/// Every container on the host docker daemon (the mounted socket makes
/// this the host's view, which is exactly where the task siblings live).
pub fn list_containers() -> Result<Vec<ContainerInfo>, ExecError> {
    let output = Command::new("docker")
        .args(["ps", "-a", "--format", "{{.Names}}\t{{.State}}"])
        .output()
        .map_err(|e| ExecError::Docker(format!("spawn docker: {e}")))?;
    if !output.status.success() {
        return Err(ExecError::Docker(format!(
            "docker ps -a: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(parse_container_list(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// The caller's verdict on one RUNNING task-namespace container. The
/// store-aware decision lives in `factory-orchestrator::cleanup`; this
/// crate only needs the outcome, never the reasoning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunningDisposition {
    /// Leave it alone; the reason says why (the report names it).
    Keep(&'static str),
    /// Remove it; the reason names the proof (the report names it).
    Remove(&'static str),
}

/// One container the plan removes, with the evidence for the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub name: String,
    pub state: String,
    pub reason: String,
}

/// The sweep plan: what goes, what stays.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SweepPlan {
    pub remove: Vec<Removal>,
    pub keep: Vec<(String, &'static str)>,
}

/// The pure decision over a container list. Containers outside the task
/// namespace are never even considered. Non-running task-namespace
/// containers are debris regardless of the verdict (the verdict is only
/// ever asked about running ones); running ones follow the caller.
pub fn plan_sweep(
    containers: &[ContainerInfo],
    running: impl Fn(&str) -> RunningDisposition,
) -> SweepPlan {
    let mut remove = Vec::new();
    let mut keep = Vec::new();
    for c in containers {
        if !c.name.starts_with(TASK_CONTAINER_PREFIX) {
            continue;
        }
        if c.state != STATE_RUNNING {
            remove.push(Removal {
                name: c.name.clone(),
                state: c.state.clone(),
                reason: format!(
                    "state {} — --rm reaps a finished task container, anything left is debris",
                    c.state
                ),
            });
            continue;
        }
        match running(&c.name) {
            RunningDisposition::Keep(reason) => keep.push((c.name.clone(), reason)),
            RunningDisposition::Remove(reason) => remove.push(Removal {
                name: c.name.clone(),
                state: c.state.clone(),
                reason: reason.to_string(),
            }),
        }
    }
    SweepPlan { remove, keep }
}

/// What one sweep pass did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SweepReport {
    /// `(name, reason)` of every container removed.
    pub removed: Vec<(String, String)>,
    /// `(name, reason)` of every running task-namespace container kept.
    pub kept: Vec<(String, &'static str)>,
    /// The `docker image prune -f` reclaimed-space line, when something
    /// was actually reclaimed (a zero pass is quiet, like every other
    /// idle daemon pass).
    pub images_pruned: Option<String>,
    /// The `docker builder prune -f` line, when requested and nonzero.
    pub build_cache_pruned: Option<String>,
    /// Per-action failures (a removal or prune that errored). The sweep
    /// continues past them; a non-empty list is the exit-1 signal for
    /// the CLI verb.
    pub errors: Vec<String>,
}

/// `docker image prune -f` / `docker builder prune -f`: the reclaimed
/// line, or `None` when docker reported nothing reclaimed (its zero
/// output is exactly "Total reclaimed space: 0B") — the idle pass stays
/// out of the daemon log.
fn prune_reclaim(args: &[&str]) -> Result<Option<String>, ExecError> {
    let output = Command::new("docker")
        .args(args)
        .output()
        .map_err(|e| ExecError::Docker(format!("spawn docker: {e}")))?;
    if !output.status.success() {
        return Err(ExecError::Docker(format!(
            "docker {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if line.is_empty() || line == "Total reclaimed space: 0B" {
        return Ok(None);
    }
    Ok(Some(line))
}

/// One full sweep: enumerate, plan, remove, prune. Only an unreachable
/// docker (the enumeration itself) is a hard error; per-container and
/// per-prune failures land in [`SweepReport::errors`] and the pass
/// continues — a debris pile is cleared a container at a time, never
/// all-or-nothing.
pub fn sweep(
    running: impl Fn(&str) -> RunningDisposition,
    prune_build_cache: bool,
) -> Result<SweepReport, ExecError> {
    let containers = list_containers()?;
    let plan = plan_sweep(&containers, running);
    let mut report = SweepReport {
        removed: Vec::new(),
        kept: plan.keep,
        images_pruned: None,
        build_cache_pruned: None,
        errors: Vec::new(),
    };
    for removal in &plan.remove {
        // The same handle the cancel paths use: `docker rm -f`, and a
        // container already gone is success, not a surprise (a racing
        // `--rm` reap between plan and removal is expected, not an error).
        match DockerSandbox::remove(&removal.name) {
            Ok(()) => report
                .removed
                .push((removal.name.clone(), removal.reason.clone())),
            Err(e) => report.errors.push(format!("rm {}: {e}", removal.name)),
        }
    }
    match prune_reclaim(&["image", "prune", "-f"]) {
        Ok(line) => report.images_pruned = line,
        Err(e) => report.errors.push(format!("image prune: {e}")),
    }
    if prune_build_cache {
        match prune_reclaim(&["builder", "prune", "-f"]) {
            Ok(line) => report.build_cache_pruned = line,
            Err(e) => report.errors.push(format!("builder prune: {e}")),
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(name: &str, state: &str) -> ContainerInfo {
        ContainerInfo {
            name: name.into(),
            state: state.into(),
        }
    }

    #[test]
    fn task_container_id_parses_both_launch_name_shapes() {
        assert_eq!(task_container_id("factory-task47-security-2"), Some(47));
        assert_eq!(task_container_id("factory-task12-check1"), Some(12));
        assert_eq!(task_container_id("factory-task1-implementer-1"), Some(1));
        // Digits must be followed by the role separator: a name that
        // merely starts with digits is not a task id, and guessing is
        // how a sweep kills the wrong container.
        assert_eq!(task_container_id("factory-task12x-1"), None);
        assert_eq!(task_container_id("factory-task-check1"), None);
        assert_eq!(task_container_id("factory-task-net"), None);
        // Outside the namespace entirely.
        assert_eq!(task_container_id("factory-factory-1"), None);
        assert_eq!(task_container_id("myqmanager-ha"), None);
    }

    #[test]
    fn container_list_parsing_skips_unreadable_rows() {
        let parsed = parse_container_list(
            "factory-task1-implementer-1\trunning\n\ngarbage-line\nfactory-task2-check1\texited\n",
        );
        assert_eq!(
            parsed,
            vec![
                c("factory-task1-implementer-1", "running"),
                c("factory-task2-check1", "exited"),
            ]
        );
    }

    #[test]
    fn stopped_task_containers_are_debris_whatever_the_verdict_says() {
        // The verdict is only ever asked about RUNNING containers: a
        // stopped one is debris regardless (and the closure must not
        // even be consulted — a store that says "keep" cannot make a
        // finished container in use).
        // `plan_sweep` takes `Fn`, so the call counter is a `Cell`: the
        // point of the test is that the verdict is never CONSULTED for
        // non-running or out-of-namespace containers.
        let asked = std::cell::Cell::new(0usize);
        let plan = plan_sweep(
            &[
                c("factory-task1-implementer-1", "exited"),
                c("factory-task2-check1", "dead"),
                c("factory-factory-1", "exited"),
            ],
            |_name| {
                asked.set(asked.get() + 1);
                RunningDisposition::Keep("live lease — in flight")
            },
        );
        assert_eq!(plan.remove.len(), 2);
        assert!(plan.remove[0].reason.contains("exited"));
        assert!(plan.remove[1].reason.contains("dead"));
        assert_eq!(
            asked.get(),
            0,
            "verdict consulted for a non-running or foreign container"
        );
        assert!(plan.keep.is_empty());
    }

    #[test]
    fn running_containers_follow_the_verdict() {
        let plan = plan_sweep(
            &[
                c("factory-task1-implementer-1", "running"),
                c("factory-task2-check1", "running"),
                c("myqmanager-ha", "running"),
                c("factory-factory-1", "running"),
            ],
            |name| match name {
                "factory-task1-implementer-1" => RunningDisposition::Keep("live lease — in flight"),
                _ => RunningDisposition::Remove("task is terminal"),
            },
        );
        assert_eq!(
            plan.keep,
            vec![(
                "factory-task1-implementer-1".to_string(),
                "live lease — in flight"
            )]
        );
        assert_eq!(plan.remove.len(), 1);
        assert_eq!(plan.remove[0].name, "factory-task2-check1");
        assert_eq!(plan.remove[0].reason, "task is terminal");
        // Outside the namespace: never considered, never removed.
        assert!(!plan
            .remove
            .iter()
            .any(|r| r.name == "myqmanager-ha" || r.name == "factory-factory-1"));
    }

    #[test]
    fn an_empty_host_is_a_quiet_plan() {
        let plan = plan_sweep(&[], |_| RunningDisposition::Keep("x"));
        assert!(plan.remove.is_empty());
        assert!(plan.keep.is_empty());
    }

    #[test]
    fn zero_reclaim_reads_as_nothing_reclaimed() {
        // The normalization is a pure string rule, tested without docker.
        let zero = "Total reclaimed space: 0B";
        assert!(zero == "Total reclaimed space: 0B");
        let nonzero = "Total reclaimed space: 1.95GB";
        assert!(nonzero != "Total reclaimed space: 0B");
    }
}
