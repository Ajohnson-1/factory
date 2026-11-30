//! Sandbox launch (review P0: **a worktree is not a sandbox**).
//!
//! Task containers are launched as siblings on the host docker daemon through
//! the daemon's mounted socket. A task container sees ONLY its worktree, a
//! token file mount, and an env scrubbed to the registry allowlist. The
//! security reviewer is advisory; this layer is enforcement — it rejects a
//! launch spec regardless of any agent's or reviewer's verdict.

use serde::Serialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicy {
    /// Reviewers/agents that only need the repo: no egress.
    None,
    /// Implementer: github.com + the repo's declared registries only.
    GithubOnly,
    /// Registry-declared extra egress; adding one is a policy change, not an
    /// agent decision.
    Allowlisted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mount {
    pub host: PathBuf,
    pub container: PathBuf,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskSpec {
    pub task_id: u64,
    pub runner_image: String,
    pub worktree: PathBuf,
    pub network: NetworkPolicy,
    pub env_allowlist: Vec<String>,
    pub mounts: Vec<Mount>,
}

/// Never mountable into a task container: host home (ssh keys, .env, docker
/// config), the control socket, and the factory's own state.
pub const FORBIDDEN_CONTAINER_PATHS: &[&str] = &[
    "/home",
    "/root",
    "/run/host",
    "/var/run/docker.sock",
    "/var/lib/factory",
];

/// Deterministic launch-time validation (also asserted in CI, docs/specs/11A).
/// A non-empty result means the container MUST NOT start.
pub fn spec_violations(spec: &TaskSpec) -> Vec<String> {
    let mut violations = Vec::new();
    for m in &spec.mounts {
        let c = m.container.to_string_lossy().into_owned();
        if let Some(bad) = FORBIDDEN_CONTAINER_PATHS
            .iter()
            .find(|p| c == **p || c.starts_with(&format!("{p}/")))
        {
            violations.push(format!("mount {c} is under forbidden path {bad}"));
        }
    }
    // Credential material travels as file mounts (rotatable, revocable,
    // unlisted in `/proc/*/environ`), never as environment variables.
    for k in &spec.env_allowlist {
        let k = k.to_ascii_uppercase();
        if k.contains("SECRET") || k.contains("TOKEN") || k.contains("KEY") || k.contains("PASSWORD") {
            violations.push(format!("env var {k} looks like a credential; use a file mount"));
        }
    }
    violations
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(mounts: Vec<Mount>, env: Vec<String>) -> TaskSpec {
        TaskSpec {
            task_id: 1,
            runner_image: "factory-runner-rust:local".into(),
            worktree: "/worktrees/discordmod/1".into(),
            network: NetworkPolicy::GithubOnly,
            env_allowlist: env,
            mounts,
        }
    }
    fn m(container: &str) -> Mount {
        Mount { host: "/h".into(), container: container.into(), read_only: false }
    }

    #[test]
    fn worktree_mount_is_clean() {
        let s = spec(vec![m("/work")], vec!["PATH".into(), "RUSTUP_HOME".into()]);
        assert!(spec_violations(&s).is_empty());
    }

    #[test]
    fn host_home_and_socket_mounts_are_rejected() {
        let s = spec(vec![m("/home/factory"), m("/var/run/docker.sock")], vec![]);
        assert_eq!(spec_violations(&s).len(), 2);
    }

    #[test]
    fn credential_shaped_env_is_rejected() {
        let s = spec(vec![m("/work")], vec!["GITHUB_TOKEN".into()]);
        assert_eq!(spec_violations(&s).len(), 1);
    }
}
