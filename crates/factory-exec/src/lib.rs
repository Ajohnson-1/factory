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
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// The M4 egress firewall: task-network provisioning, destination
/// resolution, and the (pure, argv-tested) nftables rule builder the
/// daemon installs before every networked launch (11A §2 Network row).
pub mod egress;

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

/// The dedicated docker network every networked launch joins (11A §2:
/// per-role egress, deny-by-default). The firewall's `DOCKER-USER` jump
/// matches this network's subnet verbatim, so network creation and rule
/// installation must agree on both constants (`egress::ensure_task_network`
/// pins `TASK_NETWORK_SUBNET` onto `TASK_NETWORK`).
pub const TASK_NETWORK: &str = "factory-task-net";

/// The pinned subnet of [`TASK_NETWORK`]. The firewall scopes its
/// deny-by-default chain to traffic from this range, which is exactly the
/// task containers (the daemon shares the host netns for rule installation,
/// compose.yaml `network_mode: host`, and is not in this range).
pub const TASK_NETWORK_SUBNET: &str = "172.30.0.0/16";

/// Where the minted per-launch token is bind-mounted inside a task
/// container (11A §2 Filesystem row: "worktree + token file"). `spec_violations`
/// reserves this container path for [`TaskSpec::token_file`] alone; the
/// orchestrator mounts a 0400 file copy of the repo-scoped credential here,
/// never an agent-constructed path.
pub const TOKEN_CONTAINER_PATH: &str = "/run/secrets/task_token";

/// The always-open https destinations of every networked policy (tcp 443),
/// the mechanical twin of 11A §2's "github.com + the repo's declared
/// registries" row: the GitHub transport (push/PR via the token mount) plus
/// release tarball fetches. Declared destinations in [`TaskSpec::egress`]
/// open ports **beyond** this baseline; the baseline is never agent-hidden,
/// even by `NetworkPolicy::None`-plus-empty-egress, because `None` removes
/// the network outright.
pub const BASELINE_EGRESS: &[&str] = &[
    "github.com",
    "api.github.com",
    "codeload.github.com",
    "raw.githubusercontent.com",
];

/// Why a declared egress destination is open (11A §2 Privilege-escalation
/// row: every new destination is a human-approved registry/daemon-config
/// entry, never an agent decision; the source tags which config file the
/// auditor must diff).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressSource {
    /// Declared in `config/repos.toml` (`registries` / `egress_allow`).
    Registry,
    /// The daemon-configured runtime model endpoint (the runner image's
    /// `omp` reaches it to serve every role; 11A §3 deviation note: the
    /// endpoint is a remote LAN host, so it is a daemon-config destination,
    /// never agent-chosen, and every networked launch needs it).
    RuntimeLlm,
}

/// One egress destination beyond [`BASELINE_EGRESS`]: `host` or `host:port`
/// (default 443), plus the config source that declared it. Resolution to IP
/// addresses happens at launch (`egress::resolve_egress`); a destination
/// that does not resolve is a hard launch failure, never an open hole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct EgressDest {
    pub destination: String,
    pub source: EgressSource,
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
    /// Egress destinations **beyond** [`BASELINE_EGRESS`] (11A §2 Network
    /// row, M4): each opens tcp `port` (default 443) to one resolved address
    /// of `destination` on the `FACTORY-Egress` chain for the lifetime of a
    /// networked launch. The list is orchestrator-built from registry
    /// `Registry`-source entries (`registries` / `egress_allow`) and the
    /// daemon-config `RuntimeLlm` model endpoint — never agent-set, and
    /// adding an entry is a `config/repos.toml`/daemon-config change, not a
    /// launch-time decision. `NetworkPolicy::None` must leave it empty: no
    /// network, no egress to declare.
    pub egress: Vec<EgressDest>,
    /// The minted per-launch token bind at [`TOKEN_CONTAINER_PATH`]
    /// (11A §5, M4): a 0400 file copy of the repo-scoped registry credential
    /// the container may push its task branch with. Orchestrator-set at mint
    /// time, never agent-set; `None` means the launch carries no credential
    /// at all (planner/reviewer/check identities — the token is minted only
    /// for the implementer). When `Some`, the very same mount must appear in
    /// `mounts` (the field and the mount list agree) and it is read-only by
    /// rule; `docker_args` binds it through the ordinary mount mapping,
    /// exactly once (7fc70b3: the agreement rule is what makes the single
    /// emission complete — a second dedicated emission would duplicate the
    /// bind in argv).
    pub token_file: Option<Mount>,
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

/// Is the launch-time egress firewall ON? `FACTORY_EXEC_NO_FIREWALL`
/// disables it for the unit tests only (11A §2; the daemon never sets it,
/// compose.yaml), and only when the value is TRUTHY: `1`, `true`, `yes`
/// (case-insensitive, trimmed). An unset name, an empty value, or `0`
/// leaves the firewall enforced — the old `.is_none()` test let a shell
/// that merely exported the knob (`NAME=`/`NAME=0`) silently drop the
/// firewall on real launches (M4-review finding 13). Pure over the raw
/// value: the test pins the parse without mutating process env.
pub fn no_firewall_flag(value: Option<&OsStr>) -> bool {
    let Some(value) = value else { return false };
    let value = value.to_string_lossy();
    let value = value.trim();
    !value.is_empty()
        && (value.eq_ignore_ascii_case("1")
            || value.eq_ignore_ascii_case("true")
            || value.eq_ignore_ascii_case("yes"))
}

fn firewall_enabled() -> bool {
    !no_firewall_flag(std::env::var_os("FACTORY_EXEC_NO_FIREWALL").as_deref())
}

/// Why `destination` is not a bare `host` / `host:port` literal, or `None`
/// when it is. The firewall resolves it verbatim (`egress::resolve_egress`),
/// so a scheme, a path segment, whitespace, or a non-numeric port is a
/// spec that would silently misresolve into the wrong open port or a dead
/// destination — a policy escape either way (11A §3: the destination is a
/// machine-readable config entry, not prose).
fn destination_shape(destination: &str) -> Option<&'static str> {
    if destination.is_empty() {
        return Some("destination is empty");
    }
    if destination.contains("://") {
        return Some("destination carries a scheme");
    }
    if destination.contains('/') {
        return Some("destination carries a path");
    }
    if destination.chars().any(char::is_whitespace) {
        return Some("destination carries whitespace");
    }
    match destination.split_once(':') {
        None => None,
        Some((host, port)) => {
            if host.is_empty() || port.is_empty() || port.parse::<u16>().is_err() {
                Some("port after ':' is not numeric")
            } else {
                None
            }
        }
    }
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
    // M4 egress: every declared destination must be a mechanically
    // resolvable host[:port] literal — the firewall opens exactly what the
    // spec spells, so prose-shaped destinations are a policy escape
    // (11A §2/§3).
    for d in &spec.egress {
        if let Some(why) = destination_shape(&d.destination) {
            violations.push(format!(
                "egress destination `{}` is not host[:port]: {why}",
                d.destination
            ));
        }
    }
    // The runtime model endpoint is exactly one daemon-config host; two
    // runtime_llm entries smuggle a second "endpoint" into every launch
    // (11A §3 deviation note — the model destination is daemon config, not
    // an agent choice).
    let llm_hosts = spec
        .egress
        .iter()
        .filter(|d| d.source == EgressSource::RuntimeLlm)
        .count();
    if llm_hosts > 1 {
        violations.push(format!(
            "{llm_hosts} egress destinations declare source runtime_llm; the runtime model endpoint is exactly one host"
        ));
    }
    // `None` removes the network outright (`--network none`); egress
    // declared under `None` promises an opening on a network that does not
    // exist — the launch would silently ignore the declaration (11A §2
    // Network row).
    if spec.network == NetworkPolicy::None && !spec.egress.is_empty() {
        violations.push(
            "network policy None forbids egress declarations; None removes the network".into(),
        );
    }
    // The token container path is reserved (11A §2 Filesystem row: the
    // container sees "worktree + token file" and nothing else): whatever
    // mounts at or under TOKEN_CONTAINER_PATH must be the declared
    // token_file mount itself — a different bind there sneaks host state
    // in under the credential's name.
    let on_token_path =
        |c: &str| c == TOKEN_CONTAINER_PATH || c.starts_with(&format!("{TOKEN_CONTAINER_PATH}/"));
    for m in &spec.mounts {
        let c = m.container.to_string_lossy().into_owned();
        if on_token_path(&c) && spec.token_file.as_ref() != Some(m) {
            violations.push(format!(
                "mount {c} sits on the token path; only token_file may mount at or under {TOKEN_CONTAINER_PATH}"
            ));
        }
    }
    // A named cache volume is daemon-owned directory state, never a
    // credential bind, so it may never squat the token path at all.
    for v in &spec.cache_volumes {
        let c = v.container.to_string_lossy().into_owned();
        if on_token_path(&c) {
            violations.push(format!(
                "cache volume {c} sits on the token path; {TOKEN_CONTAINER_PATH} is reserved for token_file"
            ));
        }
    }
    if let Some(t) = &spec.token_file {
        // The minted credential is read once at launch; a writable token
        // bind lets the agent rewrite its own capability — rotation
        // replaces the host file, never from inside the container (11A §5).
        if !t.read_only {
            violations.push(
                "token_file mount is writable; the token bind must be read-only (11A §5)".into(),
            );
        }
        // The container path is the constant the prompts name and the
        // reservation rules key on; any other path breaks both.
        if t.container.to_string_lossy() != TOKEN_CONTAINER_PATH {
            violations.push(format!(
                "token_file mount container path {} is not {TOKEN_CONTAINER_PATH}",
                t.container.to_string_lossy()
            ));
        }
        // A relative host path is read by docker as a named volume: the
        // "token" would be empty daemon state, not the minted file.
        if !t.host.is_absolute() {
            violations.push(format!(
                "token_file host path {} is relative; docker would read it as a volume name",
                t.host.display()
            ));
        }
        // The mount list is what `docker_args` binds; the field is what the
        // rules above reserve. If the two disagree the credential silently
        // does not arrive — the field must name a mount that is actually
        // there, with identical properties.
        if !spec.mounts.iter().any(|m| m == t) {
            violations.push(
                "token_file mount is not present in the mount list with the same properties; the field and the mount list must agree".into(),
            );
        }
    }
    violations
}

/// Pure argv mapping for `docker`; the caller must gate on `spec_violations`
/// first. Foreground (no `-d`) with `--rm`. M4: `None` gets the network
/// literally removed; every networked policy lands on [`TASK_NETWORK`], the
/// deny-by-default firewall network (`egress` scopes its chain family to
/// that subnet — the flag and the chain must agree). The worktree
/// is always mounted at /work, rw unless `worktree_readonly`.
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
    // The minted token bind (11A §5) rides the ordinary mount mapping
    // above: `spec_violations` requires `token_file` to appear in `mounts`
    // with identical properties, so emitting it again here would duplicate
    // the bind in argv (observed live in the task-7 launch logs). The
    // read-only suffix travels with the mount because the gate rejected any
    // writable token bind before docker was reached.
    for v in &spec.cache_volumes {
        args.push("-v".into());
        args.push(format!("{}:{}", v.name, v.container.to_string_lossy()));
    }
    for (name, value) in &spec.env_assignments {
        args.push("-e".into());
        args.push(format!("{name}={value}"));
    }
    match spec.network {
        NetworkPolicy::None => {
            args.push("--network".into());
            args.push("none".into());
        }
        _ => {
            args.push("--network".into());
            args.push(TASK_NETWORK.into());
        }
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
        // The token bind must exist as a real file on the HOST filesystem at
        // launch: docker fabricates a missing bind source as an empty
        // directory, so a mistargeted tokens dir would hand the container a
        // silently credential-less `/run/secrets/task_token/` — the 11A §5
        // file-mount policy degrading to fiction. The daemon mints this file
        // moments before launch, so absence is a bug or a revoked mint,
        // never a race to tolerate: fail closed, the container must not
        // start (exit run (a) live-caught exactly this: a container-$HOME
        // default resolved the dir to a path only the daemon could see).
        // The MODE is pinned too (11A §5 "mounted 0400 read-only";
        // M4-review finding 11): 0644 lets every host user read the PAT out
        // of the bind source, so a loose mode is the same leak in a
        // different place — refuse the launch, not just warn.
        if let Some(t) = &spec.token_file {
            if !t.host.is_file() {
                return Err(ExecError::SpecViolations(vec![format!(
                    "token_file host path {} is not a regular file; docker would fabricate a directory over the mint",
                    t.host.display()
                )]));
            }
            let mode = std::fs::metadata(&t.host)
                .map(|m| m.permissions().mode() & 0o7777)
                .map_err(|e| {
                    ExecError::Docker(format!("stat token_file {}: {e}", t.host.display()))
                })?;
            if mode != 0o400 {
                return Err(ExecError::SpecViolations(vec![format!(
                    "token_file {} has mode {mode:04o}; 11A §5 pins 0400 (owner-read-only)",
                    t.host.display()
                )]));
            }
        }
        // M4 fail-closed ordering: the deny-by-default firewall must be in
        // place BEFORE the container joins the task network — a container
        // that starts while the chain is missing has full-internet egress
        // until the rules land, and the whole point of the chain is that
        // egress is the exception, never the default (11A §2 Network row).
        // `None` skips all three steps: `--network none` has no egress to
        // police. `FACTORY_EXEC_NO_FIREWALL` skips them in unit tests
        // (cargo test runs without NET_ADMIN or a docker daemon; the run-
        // gating tests below prove the spec gate runs before ANY spawn, so
        // they never reach here); the daemon never sets it (compose.yaml).
        // Only a truthy value skips: an empty or `0` knob — a shell that
        // exported the name without meaning "on" — must NOT silently drop
        // the firewall (M4-review finding 13).
        if spec.network != NetworkPolicy::None && firewall_enabled() {
            egress::ensure_task_network()?;
            let targets = egress::resolve_egress(spec)?;
            egress::sync_egress_firewall(&targets, &spec.container_name)?;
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
            egress: vec![],
            token_file: None,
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
                "--network",
                "factory-task-net",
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
    fn networked_policies_take_the_task_network_flag() {
        // M4: the M1 "default bridge, no flag" era is over — networked
        // policies now join the pinned deny-by-default task network
        // (11A §2).
        for n in [NetworkPolicy::GithubOnly, NetworkPolicy::Allowlisted] {
            let mut s = spec(vec![m("/work")], vec![]);
            s.network = n;
            let args = docker_args(&s);
            let i = args
                .iter()
                .position(|a| a == "--network")
                .unwrap_or_else(|| panic!("{n:?} must take the task network"));
            assert_eq!(args[i + 1], TASK_NETWORK, "{n:?}");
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

    fn token_mount(host: &str) -> Mount {
        Mount {
            host: host.into(),
            container: TOKEN_CONTAINER_PATH.into(),
            read_only: true,
            repo_store: false,
        }
    }
    fn dest(destination: &str, source: EgressSource) -> EgressDest {
        EgressDest {
            destination: destination.into(),
            source,
        }
    }

    #[test]
    fn egress_destinations_must_be_bare_host_or_host_port() {
        // The firewall resolves each destination verbatim; a scheme, a
        // path, whitespace, or a junk port would silently open the wrong
        // thing (or nothing) — every shape gets its own exact string
        // (11A §3: machine-readable config entries, not prose).
        for (bad, why) in [
            ("", "destination is empty"),
            ("https://example.com", "destination carries a scheme"),
            ("example.com/pool", "destination carries a path"),
            ("example .com", "destination carries whitespace"),
            ("host:notaport", "port after ':' is not numeric"),
            ("host:", "port after ':' is not numeric"),
            (":443", "port after ':' is not numeric"),
            ("h:1:2", "port after ':' is not numeric"),
        ] {
            let mut s = spec(vec![m("/work")], vec![]);
            s.egress = vec![dest(bad, EgressSource::Registry)];
            let v = spec_violations(&s);
            assert_eq!(
                v,
                vec![format!(
                    "egress destination `{bad}` is not host[:port]: {why}"
                )],
                "destination {bad:?}"
            );
        }
        // The accepted shapes: bare host and host:port, IPv4 included.
        for good in ["crates.io", "192.168.0.126:12345", "static.crates.io:443"] {
            let mut s = spec(vec![m("/work")], vec![]);
            s.egress = vec![dest(good, EgressSource::RuntimeLlm)];
            assert!(
                spec_violations(&s).is_empty(),
                "{good:?}: {:?}",
                spec_violations(&s)
            );
        }
    }

    #[test]
    fn runtime_llm_is_exactly_one_destination() {
        // The model endpoint is daemon config (11A §3 deviation note);
        // declaring it twice smuggles a second "endpoint" into every
        // launch. Registry entries have no such cap.
        let mut s = spec(vec![m("/work")], vec![]);
        s.egress = vec![
            dest("192.168.0.126:12345", EgressSource::RuntimeLlm),
            dest("backup.llm:12345", EgressSource::RuntimeLlm),
            dest("crates.io", EgressSource::Registry),
        ];
        let v = spec_violations(&s);
        assert_eq!(
            v,
            vec![
                "2 egress destinations declare source runtime_llm; the runtime model endpoint is exactly one host"
                    .to_string()
            ]
        );
    }

    #[test]
    fn network_none_takes_no_egress_and_no_network() {
        // None means the network is literally removed: egress under None
        // promises an opening on a network that is not there.
        let mut s = spec(vec![m("/work")], vec![]);
        s.network = NetworkPolicy::None;
        s.egress = vec![dest("crates.io", EgressSource::Registry)];
        let v = spec_violations(&s);
        assert_eq!(
            v,
            vec![
                "network policy None forbids egress declarations; None removes the network"
                    .to_string()
            ]
        );
        // And the argv keeps its M1 shape: --network none, and with the
        // declarations gone the spec is clean.
        s.egress.clear();
        assert!(spec_violations(&s).is_empty());
        let args = docker_args(&s);
        let i = args.iter().position(|a| a == "--network").expect("none");
        assert_eq!(args[i + 1], "none");
    }

    #[test]
    fn token_mount_is_emitted_read_only_after_the_ordinary_mounts() {
        // The minted token bind rides the mount mapping (11A §5) and the
        // ro suffix is unconditional in the argv.
        let mut s = spec(
            vec![
                m("/etc/hosts"),
                token_mount("/home/factory/factory-tokens/f.token"),
            ],
            vec![],
        );
        s.token_file = Some(token_mount("/home/factory/factory-tokens/f.token"));
        s.cache_volumes = vec![CacheVolume {
            name: "cache".into(),
            container: "/cache".into(),
        }];
        assert!(spec_violations(&s).is_empty(), "{:?}", spec_violations(&s));
        let args = docker_args(&s);
        let bind = "/home/factory/factory-tokens/f.token:/run/secrets/task_token:ro";
        let token_at = args
            .windows(2)
            .position(|w| w[0] == "-v" && w[1] == bind)
            .expect("token bind");
        // Exactly once: the token mount is in `mounts` (agreement rule), so
        // a second emission here would duplicate the bind in argv.
        assert_eq!(
            args.windows(2)
                .filter(|w| w[0] == "-v" && w[1] == bind)
                .count(),
            1
        );
        let hosts_at = args
            .windows(2)
            .position(|w| w[0] == "-v" && w[1] == "/h:/etc/hosts")
            .expect("ordinary bind");
        let cache_at = args
            .windows(2)
            .position(|w| w[0] == "-v" && w[1] == "cache:/cache")
            .expect("cache bind");
        assert!(
            hosts_at < token_at && token_at < cache_at,
            "token bind must follow the ordinary mounts and precede the caches: {args:?}"
        );
    }

    #[test]
    fn token_field_and_mount_list_must_agree() {
        // The field reserves the container path; the mount list is what
        // actually reaches docker. Disagreement = the credential silently
        // never arrives.
        let mut s = spec(vec![m("/work")], vec![]);
        s.token_file = Some(token_mount("/home/factory/factory-tokens/f.token"));
        let v = spec_violations(&s);
        assert_eq!(
            v,
            vec![
                "token_file mount is not present in the mount list with the same properties; the field and the mount list must agree"
                    .to_string()
            ]
        );
        // Same path, different properties (writable host mount) is also
        // disagreement: the token rule fires, and the squat rule names the
        // intruding mount.
        let mut s = spec(vec![token_mount("/elsewhere")], vec![]);
        s.mounts[0].read_only = false;
        s.token_file = Some(token_mount("/home/factory/factory-tokens/f.token"));
        let v = spec_violations(&s);
        assert_eq!(
            v,
            vec![
                "mount /run/secrets/task_token sits on the token path; only token_file may mount at or under /run/secrets/task_token".to_string(),
                "token_file mount is not present in the mount list with the same properties; the field and the mount list must agree".to_string(),
            ]
        );
    }

    #[test]
    fn writable_token_mount_is_a_violation() {
        // Rotation replaces the host file; the container never rewrites
        // its own capability (11A §5).
        let mut s = spec(
            vec![token_mount("/home/factory/factory-tokens/f.token")],
            vec![],
        );
        s.mounts[0].read_only = false;
        s.token_file = Some(s.mounts[0].clone());
        let v = spec_violations(&s);
        assert_eq!(
            v,
            vec![
                "token_file mount is writable; the token bind must be read-only (11A §5)"
                    .to_string()
            ]
        );
    }

    #[test]
    fn token_mount_must_use_the_pinned_container_path_and_absolute_host() {
        // The prompts and the reservation rules key on TOKEN_CONTAINER_PATH;
        // a relative host path is docker volume-name plumbing, not the mint.
        let mut s = spec(
            vec![Mount {
                host: "factory-tokens/f.token".into(),
                container: "/run/secrets/agent_token".into(),
                read_only: true,
                repo_store: false,
            }],
            vec![],
        );
        s.token_file = Some(s.mounts[0].clone());
        let v = spec_violations(&s);
        assert!(
            v.contains(&"token_file mount container path /run/secrets/agent_token is not /run/secrets/task_token".to_string()),
            "{v:?}"
        );
        assert!(
            v.contains(&"token_file host path factory-tokens/f.token is relative; docker would read it as a volume name".to_string()),
            "{v:?}"
        );
        // The mount-list relative-host rule (pre-existing) also fires.
        assert_eq!(v.len(), 3, "{v:?}");
    }

    #[test]
    fn only_token_file_may_sit_on_the_token_path() {
        // Without a token_file declaration, nothing binds at or under the
        // reserved path — and a named cache volume never may.
        let s = spec(vec![m(TOKEN_CONTAINER_PATH)], vec![]);
        let v = spec_violations(&s);
        assert_eq!(
            v,
            vec![
                "mount /run/secrets/task_token sits on the token path; only token_file may mount at or under /run/secrets/task_token"
                    .to_string()
            ]
        );
        let s = spec(vec![m("/run/secrets/task_token/sub/credential")], vec![]);
        let v = spec_violations(&s);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(v[0].contains("sits on the token path"), "{v:?}");
        let mut s = spec(vec![], vec![]);
        s.cache_volumes = vec![CacheVolume {
            name: "creds".into(),
            container: TOKEN_CONTAINER_PATH.into(),
        }];
        let v = spec_violations(&s);
        assert_eq!(
            v,
            vec![
                "cache volume /run/secrets/task_token sits on the token path; /run/secrets/task_token is reserved for token_file"
                    .to_string()
            ]
        );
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

    /// Exit run (a) regression: a token_file whose host path is not a real
    /// file (mistargeted tokens dir — the daemon's container-$HOME default
    /// resolved to a path only the daemon could see) must refuse the launch,
    /// because docker would fabricate an empty DIRECTORY at the bind source
    /// and the container would run silently credential-less. Proof of
    /// non-start: the docker binary is never reached.
    #[test]
    fn run_gates_missing_token_file_before_docker() {
        let mut s = spec(vec![m("/work")], vec!["PATH".into()]);
        let mount = Mount {
            host: PathBuf::from("/definitely/not/minted/factory-test.token"),
            container: PathBuf::from(TOKEN_CONTAINER_PATH),
            read_only: true,
            repo_store: false,
        };
        s.token_file = Some(mount.clone());
        s.mounts.push(mount);
        match DockerSandbox::run(&s, None) {
            Err(ExecError::SpecViolations(v)) => {
                assert!(v.iter().any(|x| x.contains("not a regular file")), "{v:?}")
            }
            other => panic!("expected SpecViolations, got {other:?}"),
        }
    }

    #[test]
    fn no_firewall_flag_is_truthy_only() {
        // Finding 13 regression: the old `.is_none()` test turned an
        // exported-but-meaningless knob (`NAME=`, `NAME=0`) into a silently
        // disabled firewall on REAL launches. Only a truthy value disables;
        // unset/empty/zero keeps deny-by-default enforced.
        use std::ffi::OsString;
        assert!(!no_firewall_flag(None), "unset = enforced");
        for off in ["", "0", "false", "no", "off"] {
            assert!(
                !no_firewall_flag(Some(OsStr::new(off))),
                "{off:?} must NOT disable the firewall"
            );
        }
        for on in ["1", "true", "TRUE", "Yes", " 1 "] {
            assert!(
                no_firewall_flag(Some(OsStr::new(on))),
                "{on:?} disables (test knob)"
            );
        }
        // OsStr passthrough shape (what var_os actually hands back).
        assert!(!no_firewall_flag(Some(&OsString::from("0"))));
    }

    #[test]
    fn run_gates_world_readable_token_file_before_docker() {
        // Finding 11 regression: 11A §5 pins the credential bind 0400;
        // a 0644 mint is world-readable on the host, so the launch is
        // refused — proof of non-start: the error is `SpecViolations`,
        // raised before any spawn (and docker is not even reached here).
        let mut path = std::env::temp_dir();
        path.push(format!("factory-exec-mode-test-{}", std::process::id()));
        std::fs::write(&path, "ghp_secret\n").expect("write token file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let mut s = spec(vec![m("/work")], vec!["PATH".into()]);
        let mount = Mount {
            host: path.clone(),
            container: PathBuf::from(TOKEN_CONTAINER_PATH),
            read_only: true,
            repo_store: false,
        };
        s.token_file = Some(mount.clone());
        s.mounts.push(mount);
        match DockerSandbox::run(&s, None) {
            Err(ExecError::SpecViolations(v)) => {
                assert!(
                    v.iter()
                        .any(|x| x.contains("mode 0644") && x.contains("0400")),
                    "{v:?}"
                )
            }
            other => panic!("expected SpecViolations, got {other:?}"),
        }
        // The pinned mode passes the gate: the launch proceeds past it.
        // Whatever fails next fails as `Docker` (the firewall's docker
        // calls or the docker spawn — no daemon here), never as a
        // `SpecViolations` gate refusal.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).expect("chmod");
        match DockerSandbox::run(&s, None) {
            Err(ExecError::SpecViolations(v)) => {
                panic!("0400 must pass the mode gate, got {v:?}")
            }
            _ => {} // Docker(spawn/wait) or ExecResult: the gate let it through
        }
        let _ = std::fs::remove_file(&path);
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
