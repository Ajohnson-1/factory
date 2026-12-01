//! Sandbox launch (review P0: **a worktree is not a sandbox**).
//!
//! Task containers are launched as siblings on the host docker daemon through
//! the daemon's mounted socket. A task container sees ONLY its worktree, a
//! token file mount, and an env scrubbed to the registry allowlist. The
//! security reviewer is advisory; this layer is enforcement — it rejects a
//! launch spec regardless of any agent's or reviewer's verdict.
//!
//! SIBLING PATH RULE: `docker run -v` sources are resolved on the HOST
//! filesystem by the daemon, not inside the launching container. Every path a
//! spec carries (worktree, mounts, scratch) must therefore be a host path
//! verbatim — the daemon and the CLI are mounted path-identically
//! (compose.yaml, `make run`) so container-internal and host spelling agree.
//! A container-private path either fails to exist on the host or, worse, is
//! silently auto-created as an empty directory (an omp settings file mount
//! once became a directory this way and killed the run).
//!
//! The launch path is ordered: `spec_violations` is the gate, `docker_args`
//! the pure argv mapping that may only be trusted behind it, and
//! `DockerSandbox::run` the foreground executor (`--rm`, no `-d`, so the run
//! owns the container's lifetime and exit code). `remove` is the cancel-path
//! handle for containers a caller is still waiting on.

use serde::Serialize;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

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
    /// The primary checkout backing this task's git store. A linked
    /// worktree's gitdir is an absolute path inside it, so the mount is
    /// required at exactly the host path (container == host) even when
    /// that sits under a forbidden root like `/home`. Orchestrator-set;
    /// agents never construct launch specs.
    pub repo_store: bool,
}

/// Named docker volume for toolchain caches (cargo registry, npm cache). A
/// named volume is daemon-owned state, never a bind mount of the host
/// filesystem, so it is safe to share across task containers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CacheVolume {
    pub name: String,
    pub container: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskSpec {
    pub task_id: u64,
    pub runner_image: String,
    pub worktree: PathBuf,
    pub network: NetworkPolicy,
    pub env_allowlist: Vec<String>,
    pub mounts: Vec<Mount>,
    pub cache_volumes: Vec<CacheVolume>,
    /// `factory-task<id>-<role>-<seq>`: docker `--name`, the cancel handle
    /// `remove` is called with.
    pub container_name: String,
    /// Planner launches mount the repo read-only; implementer/check launches
    /// mount it writable.
    pub worktree_readonly: bool,
    /// argv inside the container. Empty is a violation: the image's default
    /// CMD is not a policy decision.
    pub command: Vec<String>,
    /// Concrete `-e NAME=VALUE` pairs. `env_allowlist` gates every name; the
    /// orchestrator puts values in the spec instead of relying on the docker
    /// CLI's ambient env.
    pub env_assignments: Vec<(String, String)>,
    /// Declared identity of the pr-agent advisory container only (M3 §10):
    /// PR-Agent accepts its GitHub token and model key as env variables —
    /// its documented interface. This is a 11A deviation scoped to that
    /// launch identity (12A/8A: policy is mechanical; the flag makes the
    /// deviation auditable, never a global name exemption). When false the
    /// credential-via-file-mount rule applies in full; the
    /// assignment-must-be-in-allowlist rule is unconditional either way.
    /// Only the pr-agent launcher sets this true.
    pub allow_credential_env: bool,
}

/// A finished foreground container run: docker's own exit code (`--rm` makes
/// it the container's; 128 when docker died without a numeric code) plus its
/// captured stdout/stderr, which for an attached run are the container's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("spec violations: {0:?}")]
    SpecViolations(Vec<String>),
    #[error("docker failed: {0}")]
    Docker(String),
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

fn credential_shaped(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.contains("SECRET")
        || name.contains("TOKEN")
        || name.contains("KEY")
        || name.contains("PASSWORD")
}

/// Deterministic launch-time validation (also asserted in CI, docs/specs/11A).
/// A non-empty result means the container MUST NOT start.
pub fn spec_violations(spec: &TaskSpec) -> Vec<String> {
    let mut violations = Vec::new();
    for m in &spec.mounts {
        let c = m.container.to_string_lossy().into_owned();
        if m.repo_store {
            // The gitdir pointer in the worktree resolves by absolute
            // host path: a repo-store mount anywhere other than its own
            // host path is dead plumbing, not a store mount.
            if m.container != m.host {
                violations.push(format!(
                    "repo-store mount {} != host path {}",
                    m.container.to_string_lossy(),
                    m.host.to_string_lossy()
                ));
            }
            continue;
        }
        if let Some(bad) = FORBIDDEN_CONTAINER_PATHS
            .iter()
            .find(|bad| c == **bad || c.starts_with(&format!("{bad}/")))
        {
            violations.push(format!("mount {c} is under forbidden path {bad}"));
        }
    }
    for v in &spec.cache_volumes {
        let c = v.container.to_string_lossy().into_owned();
        if let Some(bad) = FORBIDDEN_CONTAINER_PATHS
            .iter()
            .find(|bad| c == **bad || c.starts_with(&format!("{bad}/")))
        {
            violations.push(format!("cache volume {c} is under forbidden path {bad}"));
        }
    }
    // Credential material travels as file mounts (rotatable, revocable,
    // unlisted in `/proc/*/environ`), never as environment variables —
    // except for the one identity that declares otherwise (`allow_credential_env`,
    // pr-agent §10; auditable scope, not a name whitelist).
    for k in &spec.env_allowlist {
        if !spec.allow_credential_env && credential_shaped(k) {
            violations.push(format!(
                "env var {} looks like a credential; use a file mount",
                k.to_ascii_uppercase()
            ));
        }
    }
    // The allowlist gates every concrete assignment, not just ambient
    // passthrough: an unlisted name smuggles a policy change into a launch.
    for (name, _) in &spec.env_assignments {
        if !spec.env_allowlist.iter().any(|a| a == name) {
            violations.push(format!("env assignment {name} is not in the allowlist"));
        }
        if !spec.allow_credential_env && credential_shaped(name) {
            violations.push(format!(
                "env assignment {} looks like a credential; use a file mount",
                name.to_ascii_uppercase()
            ));
        }
    }
    // A relative host path is silently interpreted by docker as a NAMED
    // VOLUME, not a bind mount — a policy escape (host state never enters
    // the container, and a typo warms a random volume). Host paths must be
    // absolute binds; named caches are `cache_volumes`, by name.
    if !spec.worktree.is_absolute() {
        violations.push(format!(
            "worktree {} is relative; docker would read it as a volume name",
            spec.worktree.display()
        ));
    }
    for m in &spec.mounts {
        if !m.host.is_absolute() {
            violations.push(format!(
                "mount host path {} is relative; docker would read it as a volume name",
                m.host.display()
            ));
        }
    }
    if spec.container_name.is_empty() {
        violations.push("container name is empty; every launch needs its cancel handle".into());
    }
    if spec.command.is_empty() {
        violations.push("command is empty; the image default CMD is not policy".into());
    }
    violations
}

/// Pure argv mapping for `docker`; the caller must gate on `spec_violations`
/// first. Foreground (no `-d`) with `--rm`. M1 maps GithubOnly/Allowlisted to
/// the default bridge — the egress firewall is M4; `None` gets the network
/// literally removed. The worktree is always mounted at /work, rw unless
/// `worktree_readonly`.
pub fn docker_args(spec: &TaskSpec) -> Vec<String> {
    let mut args = vec![
        "run".into(),
        "--rm".into(),
        "--name".into(),
        spec.container_name.clone(),
    ];
    args.push("-v".into());
    args.push(format!(
        "{}:/work{}",
        spec.worktree.to_string_lossy(),
        if spec.worktree_readonly { ":ro" } else { "" }
    ));
    for m in &spec.mounts {
        args.push("-v".into());
        args.push(format!(
            "{}:{}{}",
            m.host.to_string_lossy(),
            m.container.to_string_lossy(),
            if m.read_only { ":ro" } else { "" }
        ));
    }
    for v in &spec.cache_volumes {
        args.push("-v".into());
        args.push(format!("{}:{}", v.name, v.container.to_string_lossy()));
    }
    for (name, value) in &spec.env_assignments {
        args.push("-e".into());
        args.push(format!("{name}={value}"));
    }
    if spec.network == NetworkPolicy::None {
        args.push("--network".into());
        args.push("none".into());
    }
    args.push("-w".into());
    args.push("/work".into());
    // Runner images bake a role ENTRYPOINT (the rust runner starts `omp`);
    // docker's argv replaces CMD, not ENTRYPOINT, so non-omp commands (bash
    // checks) must override it explicitly.
    args.push("--entrypoint".into());
    args.push(spec.command[0].clone());
    args.push(spec.runner_image.clone());
    args.extend(spec.command.iter().skip(1).cloned());
    args
}

/// Spawns `cmd` with stdout/stderr piped — `spawn` inherits them by
/// default, and `wait_with_output` then hands back EMPTY buffers while the
/// child's output streams through to this process's own terminal (live
/// runs 4-6: full JSONL on the daemon terminal, 0 B captured, exit 0).
/// `stdin` is written once before waiting; a child that exits early just
/// gets a dead pipe, and its exit code/stderr carry whatever it reached.
fn capture_stdio(
    cmd: &mut Command,
    stdin: Option<&str>,
) -> Result<std::process::Output, ExecError> {
    // Never inherit the daemon process's own stdin into a task launch: an
    // interactive terminal or a held-open pipe (the `factory run` session)
    // must not leak into the child.
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| ExecError::Docker(format!("spawn docker: {e}")))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let _ = pipe.write_all(text.as_bytes()); // drop closes stdin
    }
    child
        .wait_with_output()
        .map_err(|e| ExecError::Docker(format!("wait docker: {e}")))
}

pub struct DockerSandbox;

impl DockerSandbox {
    /// Foreground `docker run --rm` (plus `-i` only when stdin is given),
    /// capturing docker's attached stdout/stderr as the container's output.
    /// A violating spec never reaches the docker binary: the gate runs before
    /// any spawn. Non-zero container exits are NOT errors here — they are the
    /// `ExecResult` the caller judges.
    pub fn run(spec: &TaskSpec, stdin: Option<&str>) -> Result<ExecResult, ExecError> {
        let violations = spec_violations(spec);
        if !violations.is_empty() {
            return Err(ExecError::SpecViolations(violations));
        }
        let mut args = docker_args(spec);
        if stdin.is_some() {
            args.insert(1, "-i".into());
        }
        // Triage line: full argv with env values masked (launches carry
        // credential-shaped assignments), so a captured-empty or wrong-mount
        // run is diagnosable from the daemon's own stderr without rerunning.
        let logged: Vec<String> = args
            .iter()
            .map(|a| {
                // Env assignments arrive as separate `NAME=value` args; mask
                // anything of that shape that isn't a flag or a path mount.
                match a.split_once('=') {
                    Some((k, _)) if !a.starts_with('-') && !a.starts_with('/') && !k.is_empty() => {
                        format!("{k}=<set>")
                    }
                    _ => a.clone(),
                }
            })
            .collect();
        eprintln!("factory-exec: launch: docker {}", logged.join(" "));
        let output = capture_stdio(Command::new("docker").args(&args), stdin)?;
        eprintln!(
            "factory-exec: done {}: exit {:?} stdout {} B, stderr {} B",
            spec.container_name,
            output.status.code(),
            output.stdout.len(),
            output.stderr.len()
        );
        Ok(ExecResult {
            exit_code: output.status.code().unwrap_or(128),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// `docker rm -f` for cancel paths and cleanup. A container that is
    /// already gone (`--rm` reaped it, or it never started) is success, not a
    /// surprise.
    pub fn remove(name: &str) -> Result<(), ExecError> {
        let output = Command::new("docker")
            .args(["rm", "-f", name])
            .output()
            .map_err(|e| ExecError::Docker(format!("spawn docker: {e}")))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if stderr.to_ascii_lowercase().contains("no such container") {
            return Ok(());
        }
        Err(ExecError::Docker(format!(
            "docker rm -f {name}: {}",
            stderr.trim()
        )))
    }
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
            cache_volumes: vec![],
            container_name: "factory-task1-implementer-1".into(),
            worktree_readonly: false,
            command: vec!["true".into()],
            env_assignments: vec![],
            allow_credential_env: false,
        }
    }
    fn m(container: &str) -> Mount {
        Mount {
            host: "/h".into(),
            container: container.into(),
            read_only: false,
            repo_store: false,
        }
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
    fn repo_store_may_mount_under_forbidden_root_at_its_own_path() {
        let s = spec(
            vec![Mount {
                host: "/home/factory/DiscordMod".into(),
                container: "/home/factory/DiscordMod".into(),
                read_only: false,
                repo_store: true,
            }],
            vec![],
        );
        assert!(spec_violations(&s).is_empty());
    }

    #[test]
    fn repo_store_must_match_its_host_path() {
        let s = spec(
            vec![Mount {
                host: "/home/factory/DiscordMod".into(),
                container: "/repo".into(),
                read_only: false,
                repo_store: true,
            }],
            vec![],
        );
        let v = spec_violations(&s);
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("repo-store mount"), "{v:?}");
    }

    #[test]
    fn credential_shaped_env_is_rejected() {
        let s = spec(vec![m("/work")], vec!["GITHUB_TOKEN".into()]);
        assert_eq!(spec_violations(&s).len(), 1);
    }

    #[test]
    fn docker_args_maps_the_full_launch_argv() {
        let mut s = spec(
            vec![
                m("/etc/hosts"),
                Mount {
                    host: "/h/deploy_key".into(),
                    container: "/run/secrets/deploy_key".into(),
                    read_only: true,
                    repo_store: false,
                },
            ],
            vec!["PATH".into()],
        );
        s.cache_volumes = vec![CacheVolume {
            name: "factory-task1-cargo-registry".into(),
            container: "/usr/local/cargo/registry".into(),
        }];
        s.env_assignments = vec![("PATH".into(), "/usr/bin:/bin".into())];
        s.command = vec!["bash".into(), "-lc".into(), "cargo test".into()];
        assert_eq!(
            docker_args(&s),
            vec![
                "run",
                "--rm",
                "--name",
                "factory-task1-implementer-1",
                "-v",
                "/worktrees/discordmod/1:/work",
                "-v",
                "/h:/etc/hosts",
                "-v",
                "/h/deploy_key:/run/secrets/deploy_key:ro",
                "-v",
                "factory-task1-cargo-registry:/usr/local/cargo/registry",
                "-e",
                "PATH=/usr/bin:/bin",
                "-w",
                "/work",
                "--entrypoint",
                "bash",
                "factory-runner-rust:local",
                "-lc",
                "cargo test",
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn network_none_disables_egress() {
        let mut s = spec(vec![m("/work")], vec![]);
        s.network = NetworkPolicy::None;
        let args = docker_args(&s);
        let i = args
            .iter()
            .position(|a| a == "--network")
            .expect("--network none");
        assert_eq!(args[i + 1], "none");
    }

    #[test]
    fn bridge_policies_take_no_network_flag() {
        for n in [NetworkPolicy::GithubOnly, NetworkPolicy::Allowlisted] {
            let mut s = spec(vec![m("/work")], vec![]);
            s.network = n;
            assert!(
                !docker_args(&s).iter().any(|a| a == "--network"),
                "{n:?} is M1 default bridge"
            );
        }
    }

    #[test]
    fn readonly_worktree_gets_the_ro_suffix() {
        let mut s = spec(vec![], vec![]);
        s.worktree_readonly = true;
        let args = docker_args(&s);
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-v" && w[1] == "/worktrees/discordmod/1:/work:ro"));
    }

    #[test]
    fn assignment_outside_allowlist_is_a_violation() {
        let mut s = spec(vec![m("/work")], vec!["PATH".into()]);
        s.env_assignments = vec![("CARGO_HOME".into(), "/tmp/cargo".into())];
        let v = spec_violations(&s);
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("CARGO_HOME") && v[0].contains("allowlist"));
    }

    #[test]
    fn credential_shaped_assignment_is_a_violation() {
        let mut s = spec(vec![m("/work")], vec!["PATH".into()]);
        s.env_assignments = vec![("GITHUB_TOKEN".into(), "ghp_x".into())];
        let v = spec_violations(&s);
        assert!(v
            .iter()
            .any(|x| x.contains("GITHUB_TOKEN") && x.contains("credential")));
        assert!(v
            .iter()
            .any(|x| x.contains("GITHUB_TOKEN") && x.contains("allowlist")));
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn credential_env_flag_scopes_the_deviation_to_the_launch_identity() {
        // pr-agent identity (§10): token/key names pass when allowlisted…
        let mut s = spec(
            vec![m("/work")],
            vec!["GITHUB__USER_TOKEN".into(), "OPENAI__KEY".into()],
        );
        s.env_assignments = vec![
            ("GITHUB__USER_TOKEN".into(), "ghp_x".into()),
            ("OPENAI__KEY".into(), "none".into()),
        ];
        s.allow_credential_env = true;
        assert!(spec_violations(&s).is_empty(), "{:?}", spec_violations(&s));
        // …but the allowlist gate stays unconditional even when flagged.
        s.env_allowlist.retain(|n| n != "OPENAI__KEY");
        let v = spec_violations(&s);
        assert_eq!(v.len(), 1);
        assert!(v[0].contains("OPENAI__KEY") && v[0].contains("allowlist"));
        // Unflagged launches keep the full rule (an implementer must not
        // smuggle the advisor's env shape): cf. the unflagged rejection in
        // `credential_shaped_assignment_is_a_violation`.
        let mut u = s.clone();
        u.allow_credential_env = false;
        u.env_allowlist.push("OPENAI__KEY".into());
        let v = spec_violations(&u);
        assert!(v
            .iter()
            .any(|x| x.contains("OPENAI__KEY") && x.contains("credential")));
    }

    #[test]
    fn relative_host_paths_are_violations() {
        let mut s = spec(vec![m("/work")], vec![]);
        s.worktree = "factory-worktrees/1".into();
        s.mounts.push(Mount {
            host: "factory-traces/../omp-state/task-1".into(),
            container: "/agent".into(),
            read_only: false,
            repo_store: false,
        });
        let v = spec_violations(&s);
        assert_eq!(v.len(), 2);
        assert!(v.iter().all(|x| x.contains("volume name")), "{v:?}");
    }

    #[test]
    fn empty_name_or_command_is_a_violation() {
        let mut s = spec(vec![m("/work")], vec![]);
        s.container_name.clear();
        s.command.clear();
        let v = spec_violations(&s);
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn run_gates_bad_mounts_before_docker() {
        let s = spec(vec![m("/home/factory/.ssh")], vec![]);
        match DockerSandbox::run(&s, None) {
            Err(ExecError::SpecViolations(v)) => assert!(v[0].contains("forbidden path")),
            other => panic!("expected SpecViolations, got {other:?}"),
        }
    }

    #[test]
    fn run_gates_bad_env_before_docker() {
        let mut s = spec(vec![m("/work")], vec!["PATH".into()]);
        s.env_assignments = vec![("API_KEY".into(), "sk-1".into())];
        match DockerSandbox::run(&s, None) {
            Err(ExecError::SpecViolations(v)) => assert!(v.iter().any(|x| x.contains("API_KEY"))),
            other => panic!("expected SpecViolations, got {other:?}"),
        }
    }

    /// Regression for live runs 4-6: with inherited stdout/stderr,
    /// `wait_with_output` returned 0 B and the child's stream printed to
    /// the daemon terminal instead of being captured.
    #[test]
    fn capture_stdio_pipes_both_streams_and_stdin() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out-here; echo err-here >&2; echo in-$(cat)"]);
        let out = capture_stdio(&mut cmd, Some("fed")).expect("capture");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            stdout.contains("out-here") && stdout.contains("in-fed"),
            "stdout lost: {stdout:?}"
        );
        assert!(stderr.contains("err-here"), "stderr lost: {stderr:?}");
    }
}
