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
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The M4 egress firewall: task-network provisioning, destination
/// resolution, and the (pure, argv-tested) nftables rule builder the
/// daemon installs before every networked launch (11A §2 Network row).
pub mod egress;

/// Host-hygiene sweep (12A §11): the docker-state enumeration, the pure
/// removal plan, and the removal/prune executor. The liveness verdict on
/// a RUNNING task container is the caller's (only the store knows which
/// tasks are alive); this crate stays docker-only.
pub mod cleanup;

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

/// The always-open https destinations of every networked policy (tcp 443),
/// the mechanical twin of 11A §2's "github.com + the repo's declared
/// registries" row: the GitHub transport (daemon-side push/PR over the
/// deploy key — task containers carry no GitHub credential at all) plus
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
    /// A staged factory-curated skill package set (P3.10): the read-only
    /// bind class that carries `skills/` packages into opted-in task
    /// containers at [`SKILLS_CONTAINER_PATH`]. Mutually exclusive with
    /// `repo_store`; the mount-class rules in `spec_violations` pin
    /// read-only + the pinned container path + single-mount-per-spec.
    pub skills: bool,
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

/// The one container path the staged-skills mount class may use
/// (P3.10): `/skills` sits OUTSIDE every omp skill-discovery root (the
/// `/work` walk-up dirs, the `/tmp` HOME, the `/agent` agentDir), so the
/// staged set stays read-on-demand prompt-referenced packages even if
/// the `--no-skills` pin were ever revisited. `spec_violations` pins
/// `skills: true` mounts to exactly this path.
pub const SKILLS_CONTAINER_PATH: &str = "/skills";

/// Credential-shaped env NAME, tokenized on non-alphanumerics: any name
/// segment in the credential vocabulary flags the assignment.
/// Tokenizing (vs the old substring denylist) both widens coverage
/// (`AUTH`, `BEARER`, `PASSWD`, `SESSION` were missed) and drops false
/// positives (`PATH` contains "PAT", `MONKEY` contains "KEY" — neither
/// is flagged). Denylist, not allowlist: `spec_violations` is the last
/// mechanical line, and the orchestrator's assignments are the primary
/// gate.
fn credential_shaped(name: &str) -> bool {
    // Split on non-alphanumerics, then split camelCase humps inside each
    // piece (`accessToken` → ACCESS, TOKEN; `secretKey` → SECRET, KEY)
    // so single-token spellings cannot dodge the vocabulary.
    fn humps(piece: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut cur = String::new();
        let chars: Vec<char> = piece.chars().collect();
        for (i, c) in chars.iter().enumerate() {
            let boundary = i > 0
                && c.is_ascii_uppercase()
                && (chars[i - 1].is_ascii_lowercase()
                    || chars[i - 1].is_ascii_digit()
                    || (chars[i - 1].is_ascii_uppercase()
                        && chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase())));
            if boundary && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            cur.push(*c);
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    }
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .flat_map(humps)
        .any(|tok| {
            matches!(
                tok.to_ascii_uppercase().as_str(),
                "SECRET"
                    | "TOKEN"
                    | "KEY"
                    | "APIKEY"
                    | "PASSWORD"
                    | "PASSWD"
                    | "PASSPHRASE"
                    | "PASS"
                    | "PWD"
                    | "AUTH"
                    | "AUTHORIZATION"
                    | "BEARER"
                    | "SESSION"
                    | "CREDENTIAL"
                    | "CREDENTIALS"
                    | "PRIVATE"
                    | "DSN"
                    | "DATABASE"
            )
        })
}

/// Host-side sensitive source paths that must never enter a task
/// container, wherever they are mounted: credential stores by segment
/// name (`.ssh`, `.aws`, `.gnupg`, `.docker`, `.kube`), the docker
/// control socket by file name, and the account databases under `/etc`.
/// The container-side [`FORBIDDEN_CONTAINER_PATHS`] check only judged
/// the destination — a spec mounting `~/.ssh` at `/x` passed it. This is
/// the host twin; legit orchestrator mounts (checkouts, worktrees,
/// omp config files, traces) carry none of these segments.
fn host_path_sensitive(path: &Path) -> bool {
    fn lexical(path: &Path) -> bool {
        let sensitive_segment = path.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some(".ssh" | ".aws" | ".gnupg" | ".docker" | ".kube")
            )
        });
        let docker_socket = path.file_name().is_some_and(|n| n == "docker.sock");
        let etc_account_db = path.starts_with("/etc")
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| matches!(n, "shadow" | "passwd" | "gshadow" | "group"));
        sensitive_segment || docker_socket || etc_account_db
    }
    // Lexical first; canonical form second (a symlinked component can
    // hide a credential store behind an innocuous prefix). Missing
    // paths simply have no canonical form to add.
    lexical(path) || path.canonicalize().is_ok_and(|c| lexical(&c))
}

/// `-v` spec hygiene (docker parses `host:container[:ro]`): a `:` or
/// control character in any component truncates/reshapes the spec,
/// and `.`/`..` components let docker's destination cleaning diverge
/// from this gate's lexical checks. Both are violations.
fn mount_path_shape_bad(path: &Path) -> bool {
    use std::path::Component;
    path.components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
        || path
            .to_string_lossy()
            .chars()
            .any(|c| c == ':' || c.is_control())
}

/// Docker volume-name shape for cache volumes: a name is a mount
/// SOURCE in `-v name:container`, so anything else (leading `/`,
/// `:`, whitespace) is a bind-mount smuggled through the volume door.
fn valid_cache_volume_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Does `path` end with the given component suffix? (The allowed RW
/// repo-store subtrees, relative to a checkout's `.git`.)
fn path_ends_with(path: &Path, suffix: &[&str]) -> bool {
    let comps: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    comps.len() >= suffix.len()
        && comps[comps.len() - suffix.len()..]
            .iter()
            .map(String::as_str)
            .eq(suffix.iter().copied())
}

/// The RW repo-store subtrees in-container git legitimately writes:
/// objects, this repo's task-branch refs + their reflogs, and the
/// task's own worktree gitdir. Everything else under `.git` (config,
/// hooks, other refs) stays inside the read-only base mount.
fn repo_store_rw_allowed(host: &Path, task_id: u64) -> bool {
    let task_gitdir = format!("task-{task_id}");
    path_ends_with(host, &[".git", "objects"])
        || path_ends_with(host, &["refs", "heads", "factory"])
        || path_ends_with(host, &["logs", "refs", "heads", "factory"])
        || path_ends_with(host, &[".git", "worktrees", &task_gitdir])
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
        // Host-side twin of the container check below: a credential
        // store mounted at an innocuous container path is still a leak.
        // Runs for repo-store mounts too (their `continue` below skips
        // only the container-side rules).
        if host_path_sensitive(&m.host) {
            violations.push(format!(
                "mount host path {} is a sensitive credential path",
                m.host.display()
            ));
        }
        if mount_path_shape_bad(&m.host) || mount_path_shape_bad(&m.container) {
            violations.push(format!(
                "mount {}:{} carries `.`/`..` components or `:`/control characters (docker -v parse divergence)",
                m.host.display(),
                m.container.display()
            ));
        }
        if !m.container.is_absolute() {
            violations.push(format!(
                "mount container path {} is relative; destinations must be absolute",
                m.container.display()
            ));
        }
        let c = m.container.to_string_lossy().into_owned();
        // Skills-class mount (P3.10 staging): the staged set is curated
        // factory knowledge — a writable mount would let an agent rewrite
        // it for the NEXT run. Judged before the repo_store branch so
        // the mutual-exclusion rule fires for both class flags.
        if m.skills {
            if m.repo_store {
                violations.push(format!(
                    "mount {} is both repo_store and skills; the classes are mutually exclusive",
                    m.host.display()
                ));
            }
            if !m.read_only {
                violations.push(format!(
                    "skills mount {} is writable; the staged skill set must stay read-only",
                    m.host.display()
                ));
            }
            if m.container != Path::new(SKILLS_CONTAINER_PATH) {
                violations.push(format!(
                    "skills mount container {} is not {SKILLS_CONTAINER_PATH}; the staged set has one pinned path",
                    m.container.display()
                ));
            }
        }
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
            // Writable repo-store mounts are confined to the subtrees
            // in-container git writes (PR #34 review): a writable base
            // (checkout root) would put .git/config + .git/hooks in
            // agent write reach — the exact hole the nested mount
            // shape exists to close.
            if !m.read_only && !repo_store_rw_allowed(&m.host, spec.task_id) {
                violations.push(format!(
                    "writable repo-store mount {} is outside the allowed RW git subtrees (.git/objects, .git/refs/heads/factory, .git/logs/refs/heads/factory, own .git/worktrees/task-{})",
                    m.host.display(),
                    spec.task_id
                ));
            }
            continue;
        }
        if let Some(bad) = FORBIDDEN_CONTAINER_PATHS
            .iter()
            .find(|bad| m.container.starts_with(bad))
        {
            violations.push(format!("mount {c} is under forbidden path {bad}"));
        }
    }
    // At most one skills mount per spec: the staged set is a single
    // directory bind — a second skills mount is a second source the
    // prompt catalog does not know about (single-source property).
    let skills_mounts = spec.mounts.iter().filter(|m| m.skills).count();
    if skills_mounts > 1 {
        violations.push(format!(
            "{skills_mounts} skills mounts; the staged skill set is exactly one mount"
        ));
    }
    for v in &spec.cache_volumes {
        if !valid_cache_volume_name(&v.name) {
            violations.push(format!(
                "cache volume name {:?} is not a docker volume name (a `-v` source must never be a path or carry `:`)",
                v.name
            ));
        }
        if !v.container.is_absolute() {
            violations.push(format!(
                "cache volume {} container path {} is relative; destinations must be absolute",
                v.name,
                v.container.display()
            ));
        }
        if mount_path_shape_bad(&v.container) {
            violations.push(format!(
                "cache volume {} container path {} carries `.`/`..` components or `:`/control characters",
                v.name,
                v.container.display()
            ));
        }
        let c = v.container.to_string_lossy().into_owned();
        if let Some(bad) = FORBIDDEN_CONTAINER_PATHS
            .iter()
            .find(|bad| v.container.starts_with(bad))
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
    if host_path_sensitive(&spec.worktree) {
        violations.push(format!(
            "worktree {} is a sensitive credential path",
            spec.worktree.display()
        ));
    }
    if mount_path_shape_bad(&spec.worktree) {
        violations.push(format!(
            "worktree {} carries `.`/`..` components or `:`/control characters (docker -v parse divergence)",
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
    violations
}

/// Pure argv mapping for `docker`; the caller must gate on `spec_violations`
/// first. Foreground (no `-d`) with `--rm`. M4: `None` gets the network
/// literally removed; every networked policy lands on [`TASK_NETWORK`], the
/// deny-by-default firewall network (`egress` scopes its chain family to
/// that subnet — the flag and the chain must agree). The worktree
/// is always mounted at /work, rw unless `worktree_readonly`.
pub fn docker_args(spec: &TaskSpec) -> Vec<String> {
    // Hardening every launch shares (2026-12-11 audit): drop the whole
    // default capability set, refuse setuid escalation, and bound the
    // blast radius of runaway agent code — memory, CPU, and process
    // count were previously unbounded, so one hung/fork-bombing task
    // could exhaust the host. Limits are generous (full workspace
    // builds fit); they exist to stop accidents and abuse, not to
    // schedule fairly.
    let mut args = vec![
        "run".into(),
        "--rm".into(),
        "--cap-drop".into(),
        "ALL".into(),
    ];
    // Implementer shape (writable worktree; task 74 / 2026-12-22): the
    // agent must be able to `git commit` inside its own worktree, but the
    // worktree is owned by the host checkout uid while the container runs
    // under userns-remap with CapEff=0, so the kernel DAC-denies every
    // write (the git-provisioning wall). Retaining CAP_DAC_OVERRIDE
    // restores write access to the mount set the spec already declares;
    // it relaxes uid checks WITHIN those mounts and nothing else — :ro
    // mounts keep their :ro suffix (MS_RDONLY is enforced at the mount
    // layer; capabilities do not override it) and unmounted host paths
    // stay unreachable. The hardlink guard below is unaffected:
    // protected_hardlinks keys off ownership/CAP_FOWNER, which
    // DAC_OVERRIDE does not grant (verified empirically 2026-12-22:
    // /work writable, :ro writes denied, config hardlink blocked).
    // Planner/reviewer/diagnosis launches (worktree_readonly) keep the
    // full drop — they never write the worktree.
    if !spec.worktree_readonly {
        args.push("--cap-add".into());
        args.push("DAC_OVERRIDE".into());
    }
    args.extend(
        [
            "--security-opt",
            "no-new-privileges:true",
            "--memory",
            "8g",
            "--cpus",
            "4",
            "--pids-limit",
            "1024",
            "--name",
        ]
        .into_iter()
        .map(String::from),
    );
    args.push(spec.container_name.clone());
    args.push("-v".into());
    args.push(format!(
        "{}:/work{}",
        spec.worktree.to_string_lossy(),
        if spec.worktree_readonly { ":ro" } else { "" }
    ));
    // Depth-sort mounts by container path (stable): nested repo-store
    // submounts must bind AFTER their read-only base regardless of the
    // caller's vector order, or a submount emitted first is shadowed by
    // the base bind that follows it (PR #34 review).
    let mut ordered_mounts: Vec<&Mount> = spec.mounts.iter().collect();
    ordered_mounts.sort_by_key(|m| m.container.components().count());
    for m in ordered_mounts {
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
        // Hardlink guard (PR #34 review, conditional minor): the RW
        // repo-store submounts share a superblock with the RO base, so
        // on a Linux host the agent could hardlink `.git/config` into
        // an RW subtree and write through the link — defeating the RO
        // mount. (With `--cap-drop ALL` the usual case is already
        // blocked by protected_hardlinks; this refuses the launch
        // outright when the config is already linked, or when its
        // owner/mode would let container root (euid 0, egid 0, no
        // CAP_FOWNER under --cap-drop ALL) hardlink it at all —
        // owner==0, or the applicable permission class grants euid 0
        // read+write (PR #34 residual #2). The `.git` ancestor of
        // each RW repo-store mount names the config to stat.
        {
            use std::os::unix::fs::MetadataExt;
            let mut checked: Vec<PathBuf> = Vec::new();
            for m in &spec.mounts {
                if !m.repo_store || m.read_only {
                    continue;
                }
                let mut cur: Option<&Path> = Some(&m.host);
                while let Some(p) = cur {
                    if p.file_name().is_some_and(|n| n == ".git") {
                        let config = p.join("config");
                        if !checked.contains(&config) {
                            checked.push(config.clone());
                            if let Ok(md) = std::fs::metadata(&config) {
                                if md.nlink() > 1 {
                                    return Err(ExecError::SpecViolations(vec![format!(
                                        "{} has {} hard links (one inside an RW repo-store submount could rewrite the shared git config) — refusing launch",
                                        config.display(),
                                        md.nlink()
                                    )]));
                                }
                                // Owner/mode arm: would container root
                                // (euid 0 / egid 0, no CAP_FOWNER) pass
                                // protected_hardlinks' access check?
                                let mode = md.mode();
                                let (rbit, wbit) = if md.uid() == 0 {
                                    (0o400, 0o200)
                                } else if md.gid() == 0 {
                                    (0o040, 0o020)
                                } else {
                                    (0o004, 0o002)
                                };
                                if mode & rbit != 0 && mode & wbit != 0 {
                                    return Err(ExecError::SpecViolations(vec![format!(
                                        "{} (mode {:04o}, owner uid {}) is hardlinkable by container root — an RW-submount hardlink could rewrite the shared git config; chown it to a non-root user without other-write (e.g. 0640) — refusing launch",
                                        config.display(),
                                        mode & 0o7777,
                                        md.uid()
                                    )]));
                                }
                            }
                        }
                        break;
                    }
                    cur = p.parent();
                }
            }
        }
        // M4 fail-closed ordering: the deny-by-default firewall must be in
        // place BEFORE the container joins the task network — a container
        // that starts while the chain is missing has full-internet egress
        // until the rules land, and the whole point of the chain is that
        // egress is the exception, never the default (11A §2 Network row).
        // `None` skips all three steps: `--network none` has no egress to
        // police. There is deliberately NO environment bypass: a knob
        // that skips the firewall (the removed FACTORY_EXEC_NO_FIREWALL)
        // turned a stray exported variable into silently unpoliced
        // launches (M4-review finding 13, 2026-12-11 audit). Unit tests
        // prove the spec gate runs before ANY spawn, so they never reach
        // here; a valid spec in a test would fail loudly at the sync.
        if spec.network != NetworkPolicy::None {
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
        }
    }
    fn m(container: &str) -> Mount {
        Mount {
            host: "/h".into(),
            container: container.into(),
            read_only: false,
            repo_store: false,
            skills: false,
        }
    }
    /// The skills-class mount shape the gate accepts: ro at the pinned
    /// container path, neither other class flag set.
    fn skills(host: &str) -> Mount {
        Mount {
            host: host.into(),
            container: SKILLS_CONTAINER_PATH.into(),
            read_only: true,
            repo_store: false,
            skills: true,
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
    fn repo_store_readonly_base_may_mount_under_forbidden_root() {
        // RO base at its own host path: clean (the reviewer shape). A
        // WRITABLE root mount is now a violation (PR #34 review): RW
        // repo-store mounts are confined to the git subtrees
        // in-container git writes.
        let ro = spec(
            vec![Mount {
                host: "/home/factory/DiscordMod".into(),
                container: "/home/factory/DiscordMod".into(),
                read_only: true,
                repo_store: true,
                skills: false,
            }],
            vec![],
        );
        assert!(
            spec_violations(&ro).is_empty(),
            "{:?}",
            spec_violations(&ro)
        );
        let rw_root = spec(
            vec![Mount {
                host: "/home/factory/DiscordMod".into(),
                container: "/home/factory/DiscordMod".into(),
                read_only: false,
                repo_store: true,
                skills: false,
            }],
            vec![],
        );
        let v = spec_violations(&rw_root);
        assert!(
            v.iter().any(|x| x.contains("writable repo-store mount")),
            "writable checkout root must violate: {v:?}"
        );
    }

    #[test]
    fn writable_repo_store_allowed_only_in_git_subtrees() {
        // spec() helper task_id is 1.
        for (sub, ok) in [
            (".git/objects", true),
            (".git/refs/heads/factory", true),
            (".git/logs/refs/heads/factory", true),
            (".git/worktrees/task-1", true),
            (".git/refs", false),
            (".git/logs", false),
            (".git/worktrees/task-2", false),
            (".git/hooks", false),
            (".git/config", false),
        ] {
            let host = format!("/home/factory/DiscordMod/{sub}");
            let s = spec(
                vec![Mount {
                    host: host.clone().into(),
                    container: host.into(),
                    read_only: false,
                    repo_store: true,
                    skills: false,
                }],
                vec![],
            );
            let v = spec_violations(&s);
            assert_eq!(
                v.iter().any(|x| x.contains("writable repo-store mount")),
                !ok,
                "{sub} allowed={ok}: {v:?}"
            );
        }
    }

    #[test]
    fn repo_store_must_match_its_host_path() {
        let s = spec(
            vec![Mount {
                host: "/home/factory/DiscordMod".into(),
                container: "/repo".into(),
                read_only: true,
                repo_store: true,
                skills: false,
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
                    skills: false,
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
                "--cap-drop",
                "ALL",
                "--cap-add",
                "DAC_OVERRIDE",
                "--security-opt",
                "no-new-privileges:true",
                "--memory",
                "8g",
                "--cpus",
                "4",
                "--pids-limit",
                "1024",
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
    fn implementer_shape_retains_dac_override() {
        // Task 74 / 2026-12-22: the writable-worktree (implementer) launch
        // keeps CAP_DAC_OVERRIDE so the agent can `git commit` inside its
        // own worktree under userns-remap (the git-provisioning wall),
        // while the full drop is still emitted for everything else.
        let mut s = spec(vec![], vec![]);
        s.worktree_readonly = false;
        let args = docker_args(&s);
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--cap-add" && w[1] == "DAC_OVERRIDE"),
            "implementer shape must retain DAC_OVERRIDE: {args:?}"
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--cap-drop" && w[1] == "ALL"),
            "the full drop is still emitted: {args:?}"
        );
    }

    #[test]
    fn readonly_shape_drops_dac_override() {
        // Planner/reviewer/diagnosis launches (worktree_readonly) never
        // write the worktree, so they keep the full capability drop.
        let mut s = spec(vec![], vec![]);
        s.worktree_readonly = true;
        let args = docker_args(&s);
        assert!(
            !args.windows(2).any(|w| w[0] == "--cap-add"),
            "readonly shape must not carry any --cap-add: {args:?}"
        );
    }

    #[test]
    fn cap_add_leaves_readonly_mount_suffixes_untouched() {
        // The capability predicate must not disturb mount flags: a :ro
        // mount keeps its :ro suffix even when --cap-add DAC_OVERRIDE is
        // emitted for the same spec (MS_RDONLY is enforced at the mount
        // layer, not by capabilities).
        let mut s = spec(
            vec![Mount {
                host: "/h/checkout".into(),
                container: "/base".into(),
                read_only: true,
                repo_store: false,
                skills: false,
            }],
            vec![],
        );
        s.worktree_readonly = false;
        let args = docker_args(&s);
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--cap-add" && w[1] == "DAC_OVERRIDE"),
            "implementer shape retains the cap: {args:?}"
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-v" && w[1] == "/h/checkout:/base:ro"),
            "the :ro mount keeps its suffix under the cap: {args:?}"
        );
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
            skills: false,
        });
        let v = spec_violations(&s);
        // Two volume-name violations (relative worktree + relative mount
        // host) plus the shape violation for the `..` component (PR #34
        // review path hygiene).
        assert_eq!(v.len(), 3, "{v:?}");
        assert_eq!(
            v.iter().filter(|x| x.contains("volume name")).count(),
            2,
            "{v:?}"
        );
        assert!(v.iter().any(|x| x.contains("parse divergence")), "{v:?}");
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
    fn docker_args_carry_hardening_and_mount_order() {
        // Every launch drops all capabilities, refuses setuid
        // escalation, and is resource-bounded (2026-12-11 audit);
        // ordinary mounts precede cache volumes in argv order.
        let mut s = spec(vec![m("/etc/hosts")], vec![]);
        s.cache_volumes = vec![CacheVolume {
            name: "cache".into(),
            container: "/cache".into(),
        }];
        assert!(spec_violations(&s).is_empty(), "{:?}", spec_violations(&s));
        let args = docker_args(&s);
        for (flag, value) in [
            ("--cap-drop", "ALL"),
            ("--security-opt", "no-new-privileges:true"),
            ("--memory", "8g"),
            ("--cpus", "4"),
            ("--pids-limit", "1024"),
        ] {
            let at = args.iter().position(|a| a == flag).expect(flag);
            assert_eq!(args[at + 1], value, "{flag}");
        }
        let hosts_at = args
            .windows(2)
            .position(|w| w[0] == "-v" && w[1] == "/h:/etc/hosts")
            .expect("ordinary bind");
        let cache_at = args
            .windows(2)
            .position(|w| w[0] == "-v" && w[1] == "cache:/cache")
            .expect("cache bind");
        assert!(hosts_at < cache_at, "mounts precede caches: {args:?}");
    }

    #[test]
    fn skills_mount_class_requires_readonly_and_pinned_path() {
        // The clean shape: ro at /skills, no other class flag.
        let clean = spec(vec![skills("/home/factory/factory/skills")], vec![]);
        assert!(
            spec_violations(&clean).is_empty(),
            "{:?}",
            spec_violations(&clean)
        );
        // Writable: an agent could rewrite the staged set for the NEXT
        // run — refuse.
        let mut writable = skills("/h/skills");
        writable.read_only = false;
        let v = spec_violations(&spec(vec![writable], vec![]));
        assert!(
            v.iter()
                .any(|x| x.contains("writable") && x.contains("skills")),
            "{v:?}"
        );
        // Any other container path: the staged set has one pinned path.
        for bad in ["/agent/skills", "/skills/extra", "/opt/skills"] {
            let mut off = skills("/h/skills");
            off.container = bad.into();
            let v = spec_violations(&spec(vec![off], vec![]));
            assert!(
                v.iter()
                    .any(|x| x.contains("skills mount container") && x.contains("not /skills")),
                "{bad}: {v:?}"
            );
        }
        // repo_store + skills combo: mutually exclusive classes.
        let mut combo = skills("/h/skills");
        combo.repo_store = true;
        combo.container = "/h/skills".into(); // also satisfy the repo-store path rule
        let v = spec_violations(&spec(vec![combo], vec![]));
        assert!(v.iter().any(|x| x.contains("mutually exclusive")), "{v:?}");
        // Two skills mounts: the staged set is exactly one bind.
        let v = spec_violations(&spec(vec![skills("/h/a"), skills("/h/b")], vec![]));
        assert!(
            v.iter()
                .any(|x| x.contains("skills mounts") && x.contains("exactly one")),
            "{v:?}"
        );
        // The generic rules still judge skills mounts: a relative host
        // path is a docker volume name, not a bind.
        let rel = Mount {
            host: "factory-skills".into(),
            ..skills("/placeholder")
        };
        let v = spec_violations(&spec(vec![rel], vec![]));
        assert!(v.iter().any(|x| x.contains("volume name")), "{v:?}");
    }

    #[test]
    fn docker_args_renders_the_skills_mount_readonly() {
        // The pure argv mapping carries the staged set as a plain ro
        // bind — no new docker flag, `:ro` from the existing rendering.
        let s = spec(vec![skills("/home/factory/factory/skills")], vec![]);
        assert!(spec_violations(&s).is_empty(), "{:?}", spec_violations(&s));
        let args = docker_args(&s);
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-v" && w[1] == "/home/factory/factory/skills:/skills:ro"),
            "{args:?}"
        );
    }

    #[test]
    fn sensitive_host_paths_are_violations() {
        // Host-side twin (2026-12-11 audit): the old gate judged only
        // the container destination, so credentials mounted at `/x`
        // passed. Repo-store mounts are judged host-side too.
        for host in [
            "/home/factory/.ssh",
            "/home/factory/.ssh/id_ed25519",
            "/run/docker.sock",
            "/var/run/docker.sock",
            "/etc/shadow",
            "/home/factory/.aws/credentials",
        ] {
            let s = spec(
                vec![Mount {
                    host: host.into(),
                    container: "/x".into(),
                    read_only: true,
                    repo_store: false,
                    skills: false,
                }],
                vec![],
            );
            let v = spec_violations(&s);
            assert!(
                v.iter().any(|x| x.contains("sensitive credential path")),
                "{host}: {v:?}"
            );
        }
        // Repo-store exemption does not skip the host check.
        let s = spec(
            vec![Mount {
                host: "/home/factory/.ssh/checkout".into(),
                container: "/home/factory/.ssh/checkout".into(),
                read_only: false,
                repo_store: true,
                skills: false,
            }],
            vec![],
        );
        assert!(
            spec_violations(&s)
                .iter()
                .any(|x| x.contains("sensitive credential path")),
            "{:?}",
            spec_violations(&s)
        );
        // Worktree host path is judged too.
        let mut s = spec(vec![m("/work")], vec![]);
        s.worktree = "/home/factory/.gnupg/work".into();
        assert!(
            spec_violations(&s)
                .iter()
                .any(|x| x.contains("worktree") && x.contains("sensitive")),
            "{:?}",
            spec_violations(&s)
        );
    }

    #[test]
    fn credential_shaped_tokenizes_names() {
        for bad in [
            "API_KEY",
            "OPENAI__KEY",
            "GITHUB_TOKEN",
            "MY_SECRET",
            "AUTH_TOKEN",
            "BEARER",
            "PASSWD",
            "SESSION_ID",
            "APIKEY",
            "client_secret",
            "AUTHORIZATION",
            "accessToken",
            "secretKey",
            "DATABASE_URL",
            "DSN",
            "PWD",
        ] {
            assert!(credential_shaped(bad), "{bad} must flag");
        }
        for ok in [
            "PATH",
            "HOME",
            "MONKEY",
            "CARGO_TARGET_DIR",
            "GIT_TERMINAL_PROMPT",
        ] {
            assert!(!credential_shaped(ok), "{ok} must not flag");
        }
    }

    #[test]
    fn cache_volume_names_must_be_volume_names() {
        // A cache "name" is a `-v` SOURCE: `/var/run/docker.sock` there
        // would bind-mount the socket RW, through the volume door.
        for bad in ["/var/run/docker.sock", "a:b", "a/b", "", "-lead", "a b"] {
            let mut s = spec(vec![m("/work")], vec![]);
            s.cache_volumes = vec![CacheVolume {
                name: bad.into(),
                container: "/cache".into(),
            }];
            assert!(
                spec_violations(&s)
                    .iter()
                    .any(|x| x.contains("not a docker volume name")),
                "{bad:?}: {:?}",
                spec_violations(&s)
            );
        }
        let mut s = spec(vec![m("/work")], vec![]);
        s.cache_volumes = vec![CacheVolume {
            name: "factory-task1-cargo-registry".into(),
            container: "/usr/local/cargo/registry".into(),
        }];
        assert!(spec_violations(&s).is_empty(), "{:?}", spec_violations(&s));
    }

    #[test]
    fn run_gates_hardlinked_git_config_before_docker() {
        // PR #34 conditional minor: a hardlinked .git/config inside an
        // RW submount defeats the RO base on a shared superblock — the
        // launch refuses before docker spawns.
        let root =
            std::env::temp_dir().join(format!("factory-exec-hardlink-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::write(root.join(".git/config"), "[core]\n").unwrap();
        std::fs::hard_link(
            root.join(".git/config"),
            root.join(".git/objects/config-link"),
        )
        .unwrap();
        let base = root.to_string_lossy().into_owned();
        let objects = format!("{base}/.git/objects");
        let s = spec(
            vec![
                Mount {
                    host: base.clone().into(),
                    container: base.into(),
                    read_only: true,
                    repo_store: true,
                    skills: false,
                },
                Mount {
                    host: objects.clone().into(),
                    container: objects.into(),
                    read_only: false,
                    repo_store: true,
                    skills: false,
                },
            ],
            vec!["PATH".into()],
        );
        match DockerSandbox::run(&s, None) {
            Err(ExecError::SpecViolations(v)) => {
                assert!(v.iter().any(|x| x.contains("hard link")), "{v:?}")
            }
            other => panic!("expected SpecViolations, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_gates_hardlinkable_git_config_mode_before_docker() {
        // PR #34 residual #2: single-link config whose owner/mode
        // grants container root (euid 0, no CAP_FOWNER) read+write —
        // protected_hardlinks would ALLOW the agent to link it into
        // the RW submount. 0666 refuses under every test uid (owner
        // bits when root-owned, other bits otherwise).
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "factory-exec-hardlink-mode-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::write(root.join(".git/config"), "[core]\n").unwrap();
        std::fs::set_permissions(
            root.join(".git/config"),
            std::fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        let base = root.to_string_lossy().into_owned();
        let objects = format!("{base}/.git/objects");
        let s = spec(
            vec![
                Mount {
                    host: base.clone().into(),
                    container: base.into(),
                    read_only: true,
                    repo_store: true,
                    skills: false,
                },
                Mount {
                    host: objects.clone().into(),
                    container: objects.into(),
                    read_only: false,
                    repo_store: true,
                    skills: false,
                },
            ],
            vec!["PATH".into()],
        );
        match DockerSandbox::run(&s, None) {
            Err(ExecError::SpecViolations(v)) => {
                assert!(v.iter().any(|x| x.contains("hardlinkable")), "{v:?}")
            }
            other => panic!("expected SpecViolations, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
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

    #[test]
    fn run_gates_sensitive_host_before_docker() {
        // Host-side gate proof: a credential-store host path at an
        // innocuous container path refuses the launch before any spawn.
        let s = spec(
            vec![Mount {
                host: "/home/factory/.ssh".into(),
                container: "/x".into(),
                read_only: true,
                repo_store: false,
                skills: false,
            }],
            vec![],
        );
        match DockerSandbox::run(&s, None) {
            Err(ExecError::SpecViolations(v)) => {
                assert!(
                    v.iter().any(|x| x.contains("sensitive credential path")),
                    "{v:?}"
                )
            }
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
