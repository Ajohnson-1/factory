//! The M4 egress firewall (11A §2 Network row, §3: per-role egress is
//! deny-by-default and mechanical — nothing here consults a verdict).
//!
//! Task containers join [`crate::TASK_NETWORK`] (subnet
//! [`crate::TASK_NETWORK_SUBNET`]). Docker's nftables backend forwards their
//! traffic through the host's `DOCKER-USER` chain (live-verified on the
//! host: docker 29 nftables backend, `iptables`-nft manipulation from the
//! daemon container, which shares the host netns with `NET_ADMIN`,
//! compose.yaml). The chain family [`EGRESS_CHAINS`] implements the
//! default-drop:
//!
//! ```text
//! DOCKER-USER:    -s 172.30.0.0/16 -j FACTORY-Egress-A        (position 1)
//! FACTORY-Egress-A:
//!   -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT (replies, not new paths)
//!   -p udp -d 127.0.0.11 --dport 53 -j ACCEPT            (DNS to docker's embedded resolver only)
//!   -p tcp -d 127.0.0.11 --dport 53 -j ACCEPT
//!   -p tcp -d <ip> --dport <port> -m comment --comment factory-launch:<name> -j ACCEPT
//!     (one per resolved target of EVERY live launch; §2 semantics below)
//!   -j DROP                                              (deny-by-default)
//! ```
//!
//! Design facts pinned by the host probe (M4 baseline + orchestrator smoke
//! test), each enforced mechanically below:
//! - The model endpoint and every declared destination open ONLY the
//!   resolved `(ip, port)` pairs. `resolve_egress` opens EVERY address
//!   `ToSocketAddrs` returns for a host — github.com answers with four A
//!   records and clients pick any, so first-IP-only failed the live probe.
//! - The chain is rebuilt before every launch: the daemon may restart
//!   against a clean host, and a stale rule must never be load-bearing.
//! - DNS is pinned to docker's embedded resolver (`127.0.0.11`, the
//!   address containers on a user network read from resolv.conf) —
//!   2026-12-11 audit: unrestricted udp/tcp 53 to ANY destination is a
//!   bidirectional tunnel (query labels to an attacker authoritative
//!   server exfiltrate at full rate), not mere resolution. Queries to
//!   every other destination fall to the DROP.
//!
//! Two rebuild properties the M4 review found missing (findings 1/2), now
//! pinned by the protocol below and its fake-runner tests:
//! - **Atomic cutover.** The chain is built in the generation the subnet
//!   jump does NOT point at ([`EGRESS_CHAINS`] A/B) inside a single
//!   `iptables-restore` transaction (iptables-nft commits the whole restore
//!   input as one nft transaction), the jump is inserted pointing at the
//!   fresh generation BEFORE the old jump is deleted, and the old chain is
//!   retired last. Traffic is therefore judged by the new set the moment it
//!   stops being judged by the old one: a `-F` on the live chain would fall
//!   through `DOCKER-USER` to docker's accept and open EVERY running task
//!   container for the rebuild window; a mid-rebuild abort leaves the old
//!   generation installed and enforcing. The chain name carries no role or
//!   generation marker; "which set is live" is read from DOCKER-USER itself,
//!   so a crash after the flip but before the cleanup converges on the next
//!   sync (duplicate jumps deleted, orphan chain retired).
//! - **Per-launch openings survive.** One global chain with last-launcher-
//!   wins content silently closed another live container's declared egress
//!   (concurrent implementer/check launches are routine). The chain now
//!   carries the UNION over live launches: every ACCEPT rule is tagged
//!   `-m comment --comment factory-launch:<container-name>`, and each sync
//!   rebuilds from the launches `docker ps` still reports (recorded
//!   reconciliation) plus its own. Openings of dead containers drop out on
//!   the next sync; a rule with no recorded owner was not written by this
//!   protocol and is never carried (it could be anything). The union means
//!   a container transiently sees another live launch's openings while they
//!   overlap — a widening bounded by the other launch's lifetime, never
//!   below deny-by-default, and strictly stronger than the old
//!   last-launcher-wins (which could REMOVE a container's own policy).
//!
//! Impurity (docker/iptables spawns) lives behind the [`CommandRunner`]
//! seam: the real one spawns processes; the unit tests script argv-for-argv
//! protocol assertions and every failure path with a fake, no daemon needed.
//!
//! Concurrency (M4-review round 2 item 3): every launch in the daemon
//! process calls this sync before `docker run`, and reviewer/pr-agent
//! threads launch concurrently. Two mechanisms make the read-modify-write
//! race-free: a process-wide mutex makes (enumerate → classify → rebuild →
//! flip) one critical section, and a short-lived **pending-launch registry**
//! bridges the gap between "sync committed my rules" and "`docker ps`
//! reports my container" — a concurrent sync whose `docker ps` snapshot
//! predates the just-launched container treats its name as alive and carries
//! its tagged rules, instead of classifying them dead-owner and silently
//! dropping them for the container's whole life. Pending entries expire when
//! `docker ps` itself observes them, or after a bounded age if the launch
//! never started (a launch that died must not hold rules open forever). If
//! no subnet jump is live at all, the sync scans BOTH generations plus the
//! retired-predecessor [`LEGACY_EGRESS_CHAIN`] for running-owned rules
//! rather than carrying nothing (a built-but-never-jumped generation still
//! holds live launches' openings); the legacy chain and its DOCKER-USER
//! jump are themselves retired once in convergence.

use std::collections::HashSet;
use std::net::ToSocketAddrs;
use std::process::{Command, Stdio};

use crate::{ExecError, TaskSpec, BASELINE_EGRESS, TASK_NETWORK, TASK_NETWORK_SUBNET};

/// The deny-by-default egress chain family in the `filter` table, reached
/// from `DOCKER-USER` for task-subnet traffic only (11A §2 Network row).
/// The two generations exist to make the rebuild atomic: one is always the
/// live target of the subnet jump while the other is rebuilt from scratch,
/// then the jump flips. Neither name is privileged: the live one is
/// whatever DOCKER-USER points at (crash-tolerant discovery).
pub const EGRESS_CHAINS: [&str; 2] = ["FACTORY-Egress-A", "FACTORY-Egress-B"];

/// Docker's embedded DNS resolver address on user-defined networks:
/// the only `--dport 53` destination the egress chain ACCEPTs. The
/// resolver itself recurses upstream host-side; task containers never
/// speak DNS to anyone else.
pub const EMBEDDED_DNS_IP: &str = "127.0.0.11";

/// The round-1 single-generation chain name. Hosts upgraded from it still
/// carry the chain and/or its `DOCKER-USER` subnet jump; the parsers do not
/// treat it as live (only A/B are), but every sync looks for it: its
/// running-owned rules are carried (same reconciliation) and its jump and
/// chain are retired once in convergence — nothing outside the generation
/// pair may keep judging task traffic (round-2 item 3).
pub const LEGACY_EGRESS_CHAIN: &str = "FACTORY-Egress";

/// Prefix of every task container name (`factory-task<id>-<role>-<seq>`):
/// the live-launch reconciliation enumerates `docker ps` with it, and only
/// comments naming such a launch may be carried across a rebuild.
pub const TASK_NAME_PREFIX: &str = "factory-task";

/// The recorded owner of one ACCEPT rule (finding 2): the launch whose
/// spec opened the `(ip, port)` pair. `iptables -S` renders the comment,
/// so the owner survives a daemon restart and is re-validated against
/// `docker ps` on every rebuild.
pub fn launch_comment(launch: &str) -> String {
    format!("factory-launch:{launch}")
}

/// Default port when a destination carries none: the firewall opens https
/// for declared hosts, and a destination needing a non-443 port must spell
/// it (`host:port`) — an omission must never silently open the whole host.
pub const DEFAULT_EGRESS_PORT: u16 = 443;

/// A resolved egress opening: one concrete `(ip, port)` pair the chain
/// ACCEPTs. Ports ride along because the per-target rule names `--dport`;
/// the baseline is 443-only by construction (see [`crate::BASELINE_EGRESS`]).
pub type ResolvedTarget = (String, u16);

/// Parse `host[:port]` into its resolved parts, defaulting to
/// [`DEFAULT_EGRESS_PORT`]. Syntax was gated by
/// [`crate::spec_violations`]; a shape that still fails to split (a
/// non-gated caller, a future gate loosening) is an error here, never a
/// silent default that opens the wrong port.
pub fn split_destination(destination: &str) -> Result<(String, u16), ExecError> {
    match destination.split_once(':') {
        Some((host, port)) => port
            .parse::<u16>()
            .map(|p| (host.to_string(), p))
            .map_err(|_| {
                ExecError::Docker(format!(
                    "egress destination {destination}: port is not numeric"
                ))
            }),
        None if destination.is_empty() => {
            Err(ExecError::Docker("egress destination is empty".into()))
        }
        None => Ok((destination.to_string(), DEFAULT_EGRESS_PORT)),
    }
}

/// Order-preserving dedup of already-resolved `(ip, port)` pairs. The pure
/// twin of the dedup step inside [`resolve_egress`]: unit tests feed
/// pre-resolved strings and assert the exact surviving order (a resolved
/// host may answer with several addresses, and several hosts may share one
/// address — e.g. every GitHub endpoint behind Fastly; duplicated
/// `-d ip --dport` rules are argv noise the chain does not need).
pub fn dedup_targets(resolved: Vec<ResolvedTarget>) -> Vec<ResolvedTarget> {
    let mut seen = HashSet::new();
    resolved
        .into_iter()
        .filter(|t| seen.insert(t.clone()))
        .collect()
}

/// Keep the IPv4 addresses, in order, as strings (the pure half of
/// [`resolve_host_v4`], unit-testable without a resolver). IPv4-only is a
/// policy rule, not an accident: the task bridge carries no IPv6, and
/// `iptables` ip-family rules reject v6 literals — the firewall judges
/// exactly the traffic the container can send (M4-review nit: the rule was
/// only asserted implicitly, inside a DNS-dependent path).
fn keep_ipv4(addrs: impl IntoIterator<Item = std::net::SocketAddr>) -> Vec<String> {
    addrs
        .into_iter()
        .filter(|a| a.is_ipv4())
        .map(|a| a.ip().to_string())
        .collect()
}

/// Query a host once and return its IPv4 addresses as strings (empty = the
/// answer held no A record). Split out so [`resolve_to_convergence`] is
/// unit-testable with a fake rotator; the real call is std's getaddrinfo.
fn resolve_host_v4(host: &str, port: u16) -> Result<Vec<String>, String> {
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve egress {host}:{port}: {e}"))?;
    Ok(keep_ipv4(addrs))
}

/// Repeatedly resolve until two consecutive full rounds add no new address,
/// or `max_rounds` is spent. Live-verified necessity: GitHub answers
/// `github.com`/`api.github.com` with a ROTATING A record — one address per
/// query — so a single launch-time resolution allowlists one of four
/// addresses and the container intermittently cannot reach its own policy
/// destination (exit run (a) caught this: `github.com` answered 140.82.112.3
/// while the chain held the addresses an earlier query returned). The union
/// of repeated rounds is the full record set; the quiet-round stop rule
/// makes the common stable case cheap and the cap bounds the pathological
/// one. TWO consecutive quiet rounds are the stop rule (M4-review finding
/// 12): a shuffled (non-cyclic) pool can serve one quiet answer in mid-
/// rotation, so a one-round stop re-introduced the exit-run (a) failure; a
/// second independent quiet round is the cheap hedge, and the stable case
/// pays one extra query for it.
pub fn resolve_to_convergence(
    mut lookup: impl FnMut() -> Result<Vec<String>, String>,
    max_rounds: usize,
) -> Result<Vec<String>, String> {
    let mut union: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut quiet = 0usize;
    for _ in 0..max_rounds {
        let round = lookup()?;
        let grew = round.iter().any(|ip| !seen.contains(ip));
        for ip in round {
            if seen.insert(ip.clone()) {
                union.push(ip);
            }
        }
        quiet = if grew { 0 } else { quiet + 1 };
        if quiet >= 2 {
            return Ok(union);
        }
    }
    Ok(union)
}

/// Convergence budget for [`resolve_to_convergence`]: GitHub's rotation
/// cycle is four addresses, so repeated rounds converge well before this
/// cap; the cap exists for record sets that rotate more widely.
const RESOLVE_MAX_ROUNDS: usize = 12;

/// Resolve every destination of the spec to concrete firewall targets:
/// [`BASELINE_EGRESS`] at tcp 443 ∪ `spec.egress` (port default
/// [`DEFAULT_EGRESS_PORT`]), every address `ToSocketAddrs` yields per host
/// (live-verified necessity: github.com rotates across four A records),
/// deduped in order. A destination that does not resolve is a hard error —
/// fail-closed: an unresolvable destination would open nothing, and
/// launching anyway would strand the container without the very egress its
/// policy promised (11A §3: declared egress is policy, not a hint).
pub fn resolve_egress(spec: &TaskSpec) -> Result<Vec<ResolvedTarget>, ExecError> {
    let declared: Vec<(String, u16)> = BASELINE_EGRESS
        .iter()
        .map(|host| Ok((host.to_string(), DEFAULT_EGRESS_PORT)))
        .chain(
            spec.egress
                .iter()
                .map(|d| split_destination(&d.destination)),
        )
        .collect::<Result<Vec<_>, _>>()?;
    let mut resolved = Vec::new();
    for (host, port) in declared {
        // The host's own resolver must be reachable for this to run at all;
        // std's getaddrinfo reads /etc/resolv.conf directly (the daemon
        // shares the host netns, compose.yaml `network_mode: host`).
        // Resolution repeats until two consecutive rounds add no new
        // address (see [`resolve_to_convergence`] for why one query is not
        // enough). IPv4 only: the task bridge carries no IPv6 (containers
        // get no v6 route), and `iptables` ip-family rules reject v6
        // literals — the firewall judges exactly the traffic the container
        // can send. A host that answers with v6 records only is unreachable
        // from the sandbox even if allowlisted, so it is a policy mistake:
        // fail hard.
        let ips = resolve_to_convergence(|| resolve_host_v4(&host, port), RESOLVE_MAX_ROUNDS)
            .map_err(ExecError::Docker)?;
        if ips.is_empty() {
            return Err(ExecError::Docker(format!(
                "egress {host}:{port} resolved no IPv4 address; the task bridge is v4-only"
            )));
        }
        for ip in ips {
            resolved.push((ip, port));
        }
    }
    Ok(dedup_targets(resolved))
}

// ---------------------------------------------------------------- commands

/// One command result: exit code (None = killed by a signal) and both
/// captured streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl RunOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// The seam every docker/iptables spawn goes through. The unit tests
/// script it (argv-for-argv protocol assertions with no daemon); the
/// production impl is [`ProcessRunner`]. Never inherit stdio: a task
/// launch owns this process's stdio, and `wait_with_output`-style capture
/// is what the crate's launch path proved (live runs 4-6).
pub trait CommandRunner {
    fn run(
        &mut self,
        program: &str,
        args: &[&str],
        stdin: Option<&str>,
    ) -> Result<RunOutput, ExecError>;
}

/// The real runner: spawn, capture, wait.
pub struct ProcessRunner;

impl CommandRunner for ProcessRunner {
    fn run(
        &mut self,
        program: &str,
        args: &[&str],
        stdin: Option<&str>,
    ) -> Result<RunOutput, ExecError> {
        let mut cmd = Command::new(program);
        cmd.args(args);
        if let Some(text) = stdin {
            use std::io::Write;
            cmd.stdin(Stdio::piped());
            let mut child = cmd
                .spawn()
                .map_err(|e| ExecError::Docker(format!("spawn {program}: {e}")))?;
            if let Some(mut pipe) = child.stdin.take() {
                let _ = pipe.write_all(text.as_bytes()); // drop closes stdin
            }
            let out = child
                .wait_with_output()
                .map_err(|e| ExecError::Docker(format!("wait {program}: {e}")))?;
            Ok(process_output(out))
        } else {
            let out = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| ExecError::Docker(format!("spawn {program}: {e}")))?
                .wait_with_output()
                .map_err(|e| ExecError::Docker(format!("wait {program}: {e}")))?;
            Ok(process_output(out))
        }
    }
}

fn process_output(out: std::process::Output) -> RunOutput {
    RunOutput {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr)
            .into_owned()
            .trim()
            .to_string(),
    }
}

// ------------------------------------------------------------- discovery

/// The generation the DOCKER-USER subnet jump currently points at, from a
/// rendered `-S DOCKER-USER` listing: the FIRST subnet-jump rule's target,
/// `None` when there is no jump. A crashed flip leaves several — the first
/// (lowest position) is what traffic actually hits, so that is live.
pub fn parse_live_chain(docker_user: &str) -> Option<String> {
    for line in docker_user.lines() {
        if let Some(rest) = line.strip_prefix("-A DOCKER-USER ") {
            if has_subnet_match(rest) {
                if let Some(chain) = jump_target(rest) {
                    if EGRESS_CHAINS.contains(&chain.as_str()) {
                        return Some(chain);
                    }
                }
            }
        }
    }
    None
}

/// Every factory jump target in a rendered `-S DOCKER-USER` — generation
/// chains AND the legacy chain (whose jump the delete loop must clear, not
/// preserve) — in rule order, duplicates included (a crashed flip leaves
/// the old jump behind; each instance is deleted individually).
pub fn parse_subnet_jumps(docker_user: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in docker_user.lines() {
        if let Some(rest) = line.strip_prefix("-A DOCKER-USER ") {
            if has_subnet_match(rest) {
                if let Some(chain) = jump_target(rest) {
                    if EGRESS_CHAINS.contains(&chain.as_str()) || chain == LEGACY_EGRESS_CHAIN {
                        out.push(chain);
                    }
                }
            }
        }
    }
    out
}

fn has_subnet_match(rest: &str) -> bool {
    let mut words = rest.split_whitespace();
    while let Some(w) = words.next() {
        if w == "-s" {
            return words.next() == Some(TASK_NETWORK_SUBNET);
        }
    }
    false
}

fn jump_target(rest: &str) -> Option<String> {
    let mut words = rest.split_whitespace();
    while let Some(w) = words.next() {
        if w == "-j" {
            return words.next().map(str::to_string);
        }
    }
    None
}

/// The recorded owner of a rendered rule line, if the comment names a
/// factory launch. `iptables -S` renders comments verbatim (quoting shapes
/// vary: bare, `"…"`, or `'…'` — all tolerated here); a rule without a
/// factory-launch comment has no trustworthy owner and is never carried.
pub fn parse_rule_owner(line: &str) -> Option<String> {
    let rest = line.split("--comment ").nth(1)?;
    let value = rest.split_whitespace().next()?;
    let value = value.trim_matches('"').trim_matches('\'');
    let owner = value.strip_prefix("factory-launch:")?;
    (!owner.is_empty()).then(|| owner.to_string())
}

/// The carried subset of a rendered live-chain listing: rule lines owned
/// by a still-running container, as bare `-A <chain> …` rule specs (the
/// chain the caller rebuilds may be the other generation — the rules move,
/// the owner identity stays). Non-target rules (the fixed prefix, the DROP,
/// or anything this protocol does not own) are never carried: the rebuild
/// writes those itself.
pub fn parse_foreign_rules(live_listing: &str, running: &HashSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for line in live_listing.lines() {
        let Some(owner) = parse_rule_owner(line) else {
            continue;
        };
        if !owner.starts_with(TASK_NAME_PREFIX) || !running.contains(&owner) {
            continue;
        }
        let Some(rule) = line.strip_prefix("-A ") else {
            continue;
        };
        // Drop the chain NAME the rule was listed under (the first token of
        // the stripped text); the body follows.
        let Some((_chain, body)) = rule.split_once(' ') else {
            continue;
        };
        if body.contains(" -d ") && body.contains("--dport") {
            out.push(body.to_string());
        }
    }
    out
}

/// The generation to rebuild: the chain the live jump does NOT point at.
/// With no jump at all, `EGRESS_CHAINS[0]` is canonical.
pub fn spare_chain(live: Option<&str>) -> &'static str {
    match live {
        Some(c) if c == EGRESS_CHAINS[0] => EGRESS_CHAINS[1],
        _ => EGRESS_CHAINS[0],
    }
}

/// One resolved opening as an iptables rule spec for `chain`, tagged with
/// its owning launch (the recorded reconciliation, finding 2).
pub fn target_rule(chain: &str, target: &ResolvedTarget, launch: &str) -> String {
    format!(
        "-A {chain} -p tcp -d {} --dport {} -m comment --comment {} -j ACCEPT",
        target.0,
        target.1,
        launch_comment(launch)
    )
}

/// The complete `iptables-restore` body that builds `chain` from nothing:
/// declare it, flush whatever a crashed earlier sync left, write the fixed
/// prefix (established/DNS), the carried foreign openings, this launch's
/// openings, and the final DROP. One `iptables-restore` process consumes
/// this whole body as ONE atomic transaction (iptables-nft: one nft
/// commit) — nothing can observe the chain half-built, and a failure (bad
/// rule, abort, killed daemon) commits nothing, leaving the LIVE generation
/// and the jump exactly as they were.
///
/// The `--noflush` flag keeps the rest of the `filter` table (docker's own
/// chains) untouched; only `chain`'s content is replaced, via the explicit
/// `-F` inside this same transaction. The trailing `-j DROP` is the point
/// of the whole chain: anything not established/related, DNS, or an
/// explicitly resolved `(ip, port)` owned by a live launch never leaves the
/// task subnet (11A §2 "deny-by-default").
pub fn egress_restore_body(
    chain: &str,
    foreign: &[String],
    targets: &[ResolvedTarget],
    launch: &str,
) -> String {
    let mut body = String::new();
    body.push_str("*filter\n");
    body.push_str(&format!(":{chain} - [0:0]\n"));
    body.push_str(&format!("-F {chain}\n"));
    body.push_str(&format!(
        "-A {chain} -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT\n"
    ));
    body.push_str(&format!(
        "-A {chain} -p udp -d {dns} --dport 53 -j ACCEPT\n-A {chain} -p tcp -d {dns} --dport 53 -j ACCEPT\n",
        dns = EMBEDDED_DNS_IP
    ));
    for rule in foreign {
        body.push_str(&format!("-A {chain} {rule}\n"));
    }
    for target in targets {
        body.push_str(&target_rule(chain, target, launch));
        body.push('\n');
    }
    body.push_str(&format!("-A {chain} -j DROP\nCOMMIT\n"));
    body
}

// ------------------------------------------------- concurrency (round-2 item 3)

/// How long a pending launch keeps its rules "alive" for the carry filter
/// after its sync committed, if `docker ps` never starts reporting the
/// container (launch failed, `docker run` errored post-sync). Bound chosen
/// so it outlives a slow-but-successful start (image already pulled, the
/// gap is containerd spawn) yet a dead launch stops holding rules open on
/// the next sync after a short life.
pub const PENDING_LAUNCH_MAX_AGE_SECS: u64 = 300;

/// Launch names whose sync has committed rules but which `docker ps` may
/// not report yet. Purely-modelled (no threads, no time source inside) so
/// the expiry semantics are pinned by direct tests; the live instance lives
/// inside [`SyncCoordinator`].
#[derive(Debug, Default)]
pub struct PendingRegistry {
    entries: Vec<(String, std::time::Instant)>,
}

impl PendingRegistry {
    /// The launching sync records its own name when its flip commits: from
    /// that instant, any later sync must treat these rules as owned by a
    /// live container until `docker ps` proves the container (observed =
    /// expiry, it joins the running set for real) or the bound passes
    /// (the launch died; rules stop being held open).
    pub fn note(&mut self, name: &str, now: std::time::Instant) {
        self.entries.retain(|(n, _)| n != name);
        self.entries.push((name.to_string(), now));
    }

    /// Drop expired entries and entries `docker ps` has started reporting,
    /// returning the survivors — the names the carry filter must treat as
    /// alive alongside the running set.
    pub fn take_alive(
        &mut self,
        running: &HashSet<String>,
        now: std::time::Instant,
    ) -> HashSet<String> {
        let bound = std::time::Duration::from_secs(PENDING_LAUNCH_MAX_AGE_SECS);
        let mut alive = HashSet::new();
        self.entries.retain(|(name, since)| {
            let observed = running.contains(name);
            let expired = now.saturating_duration_since(*since) > bound;
            if !observed && !expired {
                alive.insert(name.clone());
                true
            } else {
                false
            }
        });
        alive
    }
}

/// The process-wide state that makes concurrent syncs safe: `lock` makes
/// the whole read-modify-write (enumerate → classify → rebuild → flip) ONE
/// critical section, `pending` bridges the window between a sync committing
/// a launch's rules and `docker ps` starting to report that container.
/// Poison on either lock is tolerated and proceeded: a holder panicking
/// mid-sync leaves iptables in a crash-tolerable shape (that is the whole
/// point of the generation design) and neither lock guards an in-memory
/// invariant a panic could have broken — the chain is the state, and a
/// stale pending entry expires on its own.
#[derive(Default)]
pub struct SyncCoordinator {
    lock: std::sync::Mutex<()>,
    pending: std::sync::Mutex<PendingRegistry>,
}

impl SyncCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// One launch's full sync under this coordinator: locked end to end;
    /// pending survivors are computed from the same `docker ps` snapshot
    /// the sync reconciles against; on success the launch is recorded
    /// pending, so the NEXT sync — whose `docker ps` may still not report
    /// this container — carries its rules instead of dropping them.
    pub fn sync(
        &self,
        runner: &mut dyn CommandRunner,
        targets: &[ResolvedTarget],
        launch: &str,
    ) -> Result<(), ExecError> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let running = running_task_containers(runner)?;
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_alive(&running, std::time::Instant::now());
        let out = sync_core(runner, targets, launch, &running, &pending);
        if out.is_ok() {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .note(launch, std::time::Instant::now());
        }
        out
    }
}

/// The daemon's single coordinator: one daemon process, one firewall.
static DEFAULT_SYNC: SyncCoordinator = SyncCoordinator {
    lock: std::sync::Mutex::new(()),
    pending: std::sync::Mutex::new(PendingRegistry {
        entries: Vec::new(),
    }),
};

// ------------------------------------------------------------------ sync

/// Install the deny-by-default chain for `targets` on behalf of launch
/// `launch` (the container name owning this launch's rules). THE production
/// entry: runs on the process-wide [`DEFAULT_SYNC`] coordinator — serialized
/// against every other launch in the daemon process, and its rules are
/// pinned pending until `docker ps` reports the container (round-2 item 3).
pub fn sync_egress_firewall(targets: &[ResolvedTarget], launch: &str) -> Result<(), ExecError> {
    let mut runner = ProcessRunner;
    DEFAULT_SYNC.sync(&mut runner, targets, launch)
}

/// The protocol, testable against any [`CommandRunner`]. Fail-closed at
/// every step except the final cleanup: a half-built SPARE generation is
/// invisible (the jump still judges traffic by the live chain), and no
/// error path ever removes the live jump — the caller must not launch on
/// `Err`, and a task container must never exist on a subnet that is not
/// policed. Isolated entry: reads `docker ps` once, carries with an EMPTY
/// pending set (no cross-call state). Steps 2–6 are [`sync_core`]; the
/// process-wide coordinator that adds the lock and the pending registry is
/// [`SyncCoordinator`]. Steps:
///
/// 1. Enumerate live task containers (`docker ps`) — the reconciliation
///    source. Unreadable = fail closed: carrying rules we cannot validate
///    against running containers is exactly the stale-state bug this fixed.
/// 2. Read DOCKER-USER ([`parse_live_chain`]) to find the live generation
///    (crash-tolerant: first jump wins; absent jump = clean host).
/// 3. Read the live chain and carry only rules owned by running containers
///    ([`parse_foreign_rules`]) — last-launcher-wins ends here.
/// 4. Build the spare generation in ONE `iptables-restore --noflush`
///    transaction ([`egress_restore_body`]). Any failure aborts here,
///    before the jump moves: the old set still enforces.
/// 5. Insert the subnet jump to the spare at DOCKER-USER position 1
///    (insertion BEFORE deletion: no traffic is ever un-judged), then
///    delete every jump to the other generation — including stale
///    duplicates a crashed flip left behind.
/// 6. Retire the old generation (flush + delete). Best-effort: the jump no
///    longer references it, so a failure here leaks an empty chain, not
///    traffic; the next sync rebuilds and retires it like any spare.
pub fn sync_egress_firewall_with(
    runner: &mut dyn CommandRunner,
    targets: &[ResolvedTarget],
    launch: &str,
) -> Result<(), ExecError> {
    let running = running_task_containers(runner)?;
    sync_core(runner, targets, launch, &running, &HashSet::new())
}

/// Steps 2–6 of the protocol, given the already-enumerated `running` set
/// and the `pending` launches to treat as alive. `running` ∪ `pending` is
/// the carry filter's alive set (round-2 item 3): `pending` names are those
/// a recent sync committed but `docker ps` may not yet report; without them
/// a concurrent sync classifies a just-launched container's rules dead-owner
/// and silently drops them for the container's whole life.
fn sync_core(
    runner: &mut dyn CommandRunner,
    targets: &[ResolvedTarget],
    launch: &str,
    running: &HashSet<String>,
    pending: &HashSet<String>,
) -> Result<(), ExecError> {
    let alive: HashSet<String> = running.union(pending).cloned().collect();
    let docker_user = render_chain(runner, "DOCKER-USER")?;
    let live = parse_live_chain(&docker_user);
    // The legacy chain matters exactly when it can still affect enforcement:
    // its subnet jump is present (rules reachable, must carry + retire), or
    // there is NO live generation jump at all (clean-host rebuild, scan
    // everything). A live generation jump with no legacy jump means the
    // legacy chain is already a non-enforcing husk from an earlier sync.
    let legacy_live = parse_subnet_jumps(&docker_user)
        .iter()
        .any(|t| t == LEGACY_EGRESS_CHAIN);
    let foreign = match &live {
        Some(chain) => {
            let listing = render_chain(runner, chain)?;
            parse_foreign_rules(&listing, &alive)
        }
        // No subnet jump is live (clean host, or a crash before the jump
        // insert left a BUILT-but-never-jumped generation): scan BOTH
        // generations instead of carrying nothing — a built chain still
        // holds live launches' openings, and losing them silently here is
        // the same defect as dropping them in the live case (round-2 item 3).
        // An absent chain is an iptables error here and simply skipped.
        None => {
            let mut carried = Vec::new();
            for chain in EGRESS_CHAINS {
                if let Ok(listing) = render_chain(runner, chain) {
                    for rule in parse_foreign_rules(&listing, &alive) {
                        if !carried.contains(&rule) {
                            carried.push(rule);
                        }
                    }
                }
            }
            carried
        }
    };
    // Legacy generation: carry its running-owned rules (same reconciliation)
    // when it can still enforce; retire it (jump via the delete loop below,
    // chain husk here) once convergence has seen it.
    let legacy_listing = if legacy_live || live.is_none() {
        render_chain(runner, LEGACY_EGRESS_CHAIN).ok()
    } else {
        None
    };
    let mut foreign = foreign;
    if let Some(listing) = &legacy_listing {
        for rule in parse_foreign_rules(listing, &alive) {
            if !foreign.contains(&rule) {
                foreign.push(rule);
            }
        }
    }
    let spare = spare_chain(live.as_deref());
    let body = egress_restore_body(spare, &foreign, targets, launch);
    let restore = runner.run("iptables-restore", &["--noflush"], Some(&body))?;
    if !restore.success() {
        return Err(ExecError::Docker(format!(
            "iptables-restore (build {spare}): {}",
            restore.stderr
        )));
    }
    // Flip: insert first so the new set enforces before the old jump goes;
    // a crash right here leaves both jumps (new first) — traffic hits the
    // new set, and the next sync deletes the stale jump.
    let insert = runner.run(
        "iptables",
        &[
            "-t",
            "filter",
            "-I",
            "DOCKER-USER",
            "1",
            "-s",
            TASK_NETWORK_SUBNET,
            "-j",
            spare,
        ],
        None,
    )?;
    if !insert.success() {
        return Err(ExecError::Docker(format!(
            "iptables insert jump to {spare}: {}",
            insert.stderr
        )));
    }
    let jumps = parse_subnet_jumps(&render_chain(runner, "DOCKER-USER")?);
    for stale in jumps.iter().filter(|t| t.as_str() != spare) {
        let delete = runner.run(
            "iptables",
            &[
                "-t",
                "filter",
                "-D",
                "DOCKER-USER",
                "-s",
                TASK_NETWORK_SUBNET,
                "-j",
                stale.as_str(),
            ],
            None,
        )?;
        if !delete.success() {
            return Err(ExecError::Docker(format!(
                "iptables delete stale jump to {stale}: {}",
                delete.stderr
            )));
        }
    }
    if let Some(old) = live.as_deref().filter(|c| *c != spare) {
        let flush = runner.run("iptables", &["-t", "filter", "-F", old], None)?;
        let retire = runner.run("iptables", &["-t", "filter", "-X", old], None)?;
        if !(flush.success() && retire.success()) {
            eprintln!(
                "factory-exec: egress: could not retire chain {old}: {} / {}",
                flush.stderr, retire.stderr
            );
        }
    }
    // Retire the legacy chain once convergence has seen it (round-2 item 3):
    // its subnet jump — if it still existed — was superseded by the insert
    // above and cleared by the delete loop (`parse_subnet_jumps` includes
    // it); what remains is the empty husk. Best-effort like the generation
    // retire: the jump no longer references it, so a failure leaks a chain
    // object, not enforcement.
    if legacy_listing.is_some() {
        let flush = runner.run(
            "iptables",
            &["-t", "filter", "-F", LEGACY_EGRESS_CHAIN],
            None,
        )?;
        let retire = runner.run(
            "iptables",
            &["-t", "filter", "-X", LEGACY_EGRESS_CHAIN],
            None,
        )?;
        if !(flush.success() && retire.success()) {
            eprintln!(
                "factory-exec: egress: could not retire legacy chain {LEGACY_EGRESS_CHAIN}: {} / {}",
                flush.stderr, retire.stderr
            );
        }
    }
    Ok(())
}

fn render_chain(runner: &mut dyn CommandRunner, chain: &str) -> Result<String, ExecError> {
    let out = runner.run("iptables", &["-t", "filter", "-S", chain], None)?;
    if !out.success() {
        return Err(ExecError::Docker(format!(
            "iptables -S {chain}: {}",
            out.stderr
        )));
    }
    Ok(out.stdout)
}

/// The names of running task containers — the live-launch set the chain
/// reconciles against. Exact prefix match on the name (the `name=` filter
/// is a substring match, so the set is filtered here too).
pub fn running_task_containers(
    runner: &mut dyn CommandRunner,
) -> Result<HashSet<String>, ExecError> {
    let out = runner.run(
        "docker",
        &[
            "ps",
            "--filter",
            &format!("name={TASK_NAME_PREFIX}"),
            "--format",
            "{{.Names}}",
        ],
        None,
    )?;
    if !out.success() {
        return Err(ExecError::Docker(format!(
            "docker ps (live task set): {}",
            out.stderr
        )));
    }
    Ok(out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|n| n.starts_with(TASK_NAME_PREFIX) && !n.is_empty())
        .map(str::to_string)
        .collect())
}

// ------------------------------------------------------------- network

/// Make sure [`TASK_NETWORK`] exists with the pinned subnet, so container
/// traffic traverses the firewall's source range. Inspect-or-create via the
/// mounted socket (siblings, never nested — same path rule as every docker
/// call in this crate). A create racing another launcher ("already exists")
/// is success only after the subnet pin is CONFIRMED (M4-review finding 3):
/// if `factory-task-net` exists with a foreign subnet, the
/// `-s 172.30.0.0/16` jump matches nothing and ALL task traffic is
/// unpoliced behind a green daemon — so every inspect-success path reads
/// the subnet and refuses the launch unless it equals
/// [`TASK_NETWORK_SUBNET`].
pub fn ensure_task_network() -> Result<(), ExecError> {
    let mut runner = ProcessRunner;
    ensure_task_network_with(&mut runner)
}

pub fn ensure_task_network_with(runner: &mut dyn CommandRunner) -> Result<(), ExecError> {
    let inspect = runner.run("docker", &["network", "inspect", TASK_NETWORK], None)?;
    if inspect.success() {
        return verify_task_network_subnet(runner);
    }
    let create = runner.run(
        "docker",
        &[
            "network",
            "create",
            "--driver",
            "bridge",
            "--subnet",
            TASK_NETWORK_SUBNET,
            TASK_NETWORK,
        ],
        None,
    )?;
    if create.success() {
        return Ok(());
    }
    if create
        .stderr
        .to_ascii_lowercase()
        .contains("already exists")
    {
        // The inspect raced another launcher's create: the network exists
        // now, so confirm the pin before trusting it.
        return verify_task_network_subnet(runner);
    }
    Err(ExecError::Docker(format!(
        "docker network create {TASK_NETWORK}: {}",
        create.stderr
    )))
}

/// Read `factory-task-net`'s subnet(s) and refuse anything but the pinned
/// one. Multiple subnets on one bridge already break the pin (the firewall
/// would police only part of the traffic), so exactly-one-equals is the
/// rule; a read failure is fail-closed like every other status check here.
pub fn verify_task_network_subnet(runner: &mut dyn CommandRunner) -> Result<(), ExecError> {
    let out = runner.run(
        "docker",
        &[
            "network",
            "inspect",
            "--format",
            "{{range .IPAM.Config}}{{.Subnet}} {{end}}",
            TASK_NETWORK,
        ],
        None,
    )?;
    if !out.success() {
        return Err(ExecError::Docker(format!(
            "docker network inspect {TASK_NETWORK} subnet: {}",
            out.stderr
        )));
    }
    let subnets: Vec<String> = out.stdout.split_whitespace().map(str::to_string).collect();
    if subnets.len() == 1 && subnets[0] == TASK_NETWORK_SUBNET {
        return Ok(());
    }
    Err(ExecError::Docker(format!(
        "network {TASK_NETWORK} carries subnet(s) {subnets:?}; the firewall judges only \
         {TASK_NETWORK_SUBNET} — a foreign subnet leaves task traffic UNPOLICED, so the \
         launch is refused (delete the network and relaunch)"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exit run (a) regression: GitHub rotates its A record one address per
    /// query, so a single resolution allowlists 1 of 4 and the container
    /// intermittently cannot reach its own declared egress. Convergence must
    /// collect the full rotation, stop only after TWO consecutive quiet
    /// rounds (finding 12), respect the cap, and propagate resolver errors.
    #[test]
    fn rotating_answers_converge_to_the_full_record_set() {
        let cycle = [
            "140.82.112.3",
            "140.82.113.9",
            "140.82.114.3",
            "140.82.112.4",
        ];
        let mut i = 0usize;
        let got = resolve_to_convergence(
            || Ok(vec![cycle[i % cycle.len()].to_string()]).inspect(|_| i += 1),
            12,
        )
        .expect("resolve");
        assert_eq!(
            got.len(),
            4,
            "every rotated address is allowlisted: {got:?}"
        );
        assert_eq!(i, 6, "four growth rounds + two quiet rounds: {i}");
    }

    /// Finding 12 pin: a SHUFFLED (non-cyclic) pool that answers one round
    /// from the already-seen set mid-rotation must not stop the loop — the
    /// old one-quiet-round rule did, re-introducing the exit-run (a) defect
    /// for any pool that is not a strict cycle.
    #[test]
    fn one_quiet_round_does_not_stop_the_rotation() {
        let answers = [
            vec!["1.1.1.1"],
            vec!["1.1.1.1"], // quiet by accident (shuffle), more remain
            vec!["2.2.2.2"],
            vec!["2.2.2.2"],
        ];
        let mut i = 0usize;
        let got = resolve_to_convergence(
            || {
                Ok(answers[i % answers.len()]
                    .iter()
                    .map(|s| s.to_string())
                    .collect())
                .inspect(|_| i += 1)
            },
            12,
        )
        .expect("resolve");
        assert_eq!(got, vec!["1.1.1.1".to_string(), "2.2.2.2".to_string()]);
        // round1 growth, round2 quiet-by-accident, round3 growth (quiet
        // reset), round4+round5 quiet — only now the stop rule fires.
        assert_eq!(i, 5, "two CONSECUTIVE quiet rounds required: {i}");
    }

    #[test]
    fn single_answer_needs_two_quiet_rounds() {
        let mut calls = 0usize;
        let got = resolve_to_convergence(
            || Ok(vec!["151.101.130.137".to_string()]).inspect(|_| calls += 1),
            12,
        )
        .expect("resolve");
        assert_eq!(got, vec!["151.101.130.137".to_string()]);
        assert_eq!(calls, 3, "one answer round + two quiet rounds (finding 12)");
    }

    #[test]
    fn endless_rotation_respects_the_cap() {
        let mut i = 0usize;
        let got = resolve_to_convergence(
            || {
                i += 1;
                Ok(vec![format!("10.0.0.{i}")])
            },
            3,
        )
        .expect("resolve");
        assert_eq!(got.len(), 3, "cap bounds the work: {got:?}");
        assert_eq!(i, 3);
    }

    #[test]
    fn resolver_error_propagates_fail_closed() {
        let err = resolve_to_convergence(|| Err("dns down".to_string()), 12)
            .expect_err("error must surface");
        assert_eq!(err, "dns down");
    }

    #[test]
    fn destinations_split_with_the_pinned_default_port() {
        assert_eq!(
            split_destination("crates.io").expect("bare host"),
            ("crates.io".to_string(), DEFAULT_EGRESS_PORT)
        );
        assert_eq!(
            split_destination("192.168.0.126:12345").expect("host:port"),
            ("192.168.0.126".to_string(), 12345)
        );
        split_destination("").expect_err("empty is an error, not a default");
        split_destination("host:not-a-port").expect_err("junk port never defaults to 443");
    }

    #[test]
    fn resolved_targets_dedup_in_order() {
        // Pre-resolved strings: duplicate (ip, port) pairs collapse to
        // their first occurrence (github's four A records are distinct IPs,
        // all kept; the baseline and a registry entry sharing one IP yield
        // one rule).
        let input = vec![
            ("140.82.112.9".to_string(), 443u16),
            ("140.82.113.9".to_string(), 443u16),
            ("140.82.112.9".to_string(), 443u16),
            ("151.101.1.183".to_string(), 443u16),
            ("151.101.1.183".to_string(), 8080u16),
        ];
        assert_eq!(
            dedup_targets(input),
            vec![
                ("140.82.112.9".to_string(), 443u16),
                ("140.82.113.9".to_string(), 443u16),
                ("151.101.1.183".to_string(), 443u16),
                ("151.101.1.183".to_string(), 8080u16),
            ]
        );
    }

    #[test]
    fn only_ipv4_answers_reach_the_firewall() {
        // M4-review nit regression for the v4-only rule: the task bridge
        // has no IPv6 route and `iptables` (ip-family) rejects v6 literals,
        // so a mixed answer must yield exactly the v4 addresses, order
        // kept — and a v6-only answer yields the empty set, which
        // `resolve_egress` turns into a hard launch error (fail-closed:
        // allowlisting a v6-only host would promise egress the sandbox
        // cannot use).
        let mixed: Vec<std::net::SocketAddr> = vec![
            "[2606:50c0:8000::7]:443".parse().unwrap(),
            "140.82.112.4:443".parse().unwrap(),
            "[2606:50c0:8001::6]:443".parse().unwrap(),
            "140.82.113.4:443".parse().unwrap(),
        ];
        assert_eq!(
            keep_ipv4(mixed),
            vec!["140.82.112.4".to_string(), "140.82.113.4".to_string()],
        );
        let v6_only: Vec<std::net::SocketAddr> = vec!["[2606:50c0:8000::7]:443".parse().unwrap()];
        assert!(keep_ipv4(v6_only).is_empty(), "v6 never reaches the chain");
    }

    // ---------------------------------------------------------------- pure protocol pieces

    const JUMP_A: &str =
        "-A DOCKER-USER -s 172.30.0.0/16 -m addrtype ! --dst-type local -j FACTORY-Egress-A\n";
    const RETURN: &str = "-A DOCKER-USER -j RETURN\n";

    #[test]
    fn live_chain_is_the_first_subnet_jump() {
        assert_eq!(
            parse_live_chain(JUMP_A).as_deref(),
            Some("FACTORY-Egress-A")
        );
        assert_eq!(
            parse_live_chain(&format!(
                "{JUMP_A}-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-B\n{RETURN}"
            ))
            .as_deref(),
            Some("FACTORY-Egress-A"),
            "a crashed flip leaves both jumps; the first is what traffic hits"
        );
        assert_eq!(parse_live_chain(RETURN), None, "no jump = clean host");
        assert_eq!(
            parse_live_chain("-A DOCKER-USER -s 10.99.0.0/16 -j FACTORY-Egress-A\n"),
            None,
            "a jump scoped to a foreign subnet is not ours"
        );
        assert_eq!(
            parse_live_chain("-A DOCKER-USER -s 172.30.0.0/16 -j SOME-OTHER\n"),
            None,
            "a foreign target on our subnet is not ours"
        );
    }

    #[test]
    fn subnet_jumps_list_every_instance_in_order() {
        let listing = format!(
            "-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-B\n{JUMP_A}-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-B\n{RETURN}"
        );
        assert_eq!(
            parse_subnet_jumps(&listing),
            vec![
                "FACTORY-Egress-B".to_string(),
                "FACTORY-Egress-A".to_string(),
                "FACTORY-Egress-B".to_string(),
            ],
            "duplicates are listed so each is deleted individually"
        );
    }

    #[test]
    fn rule_owner_survives_the_quote_shapes() {
        assert_eq!(
            parse_rule_owner("--comment factory-launch:factory-task9-implementer-1"),
            Some("factory-task9-implementer-1".into())
        );
        assert_eq!(
            parse_rule_owner("--comment \"factory-launch:factory-task1-check0\""),
            Some("factory-task1-check0".into())
        );
        assert_eq!(
            parse_rule_owner("--comment 'factory-launch:x' -j ACCEPT"),
            Some("x".into())
        );
        assert_eq!(parse_rule_owner("-j ACCEPT"), None, "no comment no owner");
        assert_eq!(
            parse_rule_owner("--comment something-else -j ACCEPT"),
            None,
            "a comment that is not a launch tag owns nothing"
        );
    }

    #[test]
    fn foreign_rules_are_carried_only_for_running_launches() {
        // Finding 2: the live chain's foreign openings survive iff their
        // owning launch still runs. Dead owners drop (reconciliation);
        // untagged rules drop (never written by this protocol); fixed
        // prefix rules never carry (the rebuild writes its own).
        let live = "\
-A FACTORY-Egress-A -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
-A FACTORY-Egress-A -p tcp -d 140.82.112.9 --dport 443 -m comment --comment factory-launch:factory-task9-implementer-1 -j ACCEPT
-A FACTORY-Egress-A -p tcp -d 151.101.1.183 --dport 443 -m comment --comment \"factory-launch:factory-task2-check0\" -j ACCEPT
-A FACTORY-Egress-A -p tcp -d 8.8.8.8 --dport 53 -m comment --comment factory-launch:factory-task1-planner-1 -j ACCEPT
-A FACTORY-Egress-A -j DROP
";
        let running: HashSet<String> = ["factory-task9-implementer-1", "factory-task2-check0"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let carried = parse_foreign_rules(live, &running);
        assert_eq!(
            carried,
            vec![
                "-p tcp -d 140.82.112.9 --dport 443 -m comment --comment factory-launch:factory-task9-implementer-1 -j ACCEPT".to_string(),
                "-p tcp -d 151.101.1.183 --dport 443 -m comment --comment \"factory-launch:factory-task2-check0\" -j ACCEPT".to_string(),
            ],
            "live owners carried verbatim; dead owner and prefix dropped"
        );
    }

    #[test]
    fn spare_chain_is_the_generation_the_jump_does_not_use() {
        assert_eq!(spare_chain(Some("FACTORY-Egress-A")), "FACTORY-Egress-B");
        assert_eq!(spare_chain(Some("FACTORY-Egress-B")), "FACTORY-Egress-A");
        assert_eq!(
            spare_chain(None),
            "FACTORY-Egress-A",
            "clean host: canonical first"
        );
    }

    #[test]
    fn restore_body_is_the_complete_atomic_chain() {
        // The whole chain in one transaction: declare, flush (crash debris),
        // prefix, carried foreign openings, this launch's tagged openings,
        // final DROP.
        let foreign = vec![
            "-p tcp -d 151.101.1.183 --dport 443 -m comment --comment factory-launch:factory-task2-check0 -j ACCEPT".to_string(),
        ];
        let targets = vec![("140.82.112.9".to_string(), 443u16)];
        let body = egress_restore_body(
            "FACTORY-Egress-B",
            &foreign,
            &targets,
            "factory-task9-implementer-2",
        );
        assert_eq!(
            body,
            "\
*filter
:FACTORY-Egress-B - [0:0]
-F FACTORY-Egress-B
-A FACTORY-Egress-B -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
-A FACTORY-Egress-B -p udp -d 127.0.0.11 --dport 53 -j ACCEPT
-A FACTORY-Egress-B -p tcp -d 127.0.0.11 --dport 53 -j ACCEPT
-A FACTORY-Egress-B -p tcp -d 151.101.1.183 --dport 443 -m comment --comment factory-launch:factory-task2-check0 -j ACCEPT
-A FACTORY-Egress-B -p tcp -d 140.82.112.9 --dport 443 -m comment --comment factory-launch:factory-task9-implementer-2 -j ACCEPT
-A FACTORY-Egress-B -j DROP
COMMIT
"
        );
        // Empty targets is still a complete deny-all chain.
        let deny_all = egress_restore_body("FACTORY-Egress-A", &[], &[], "factory-task1-planner-1");
        assert!(deny_all.ends_with("-A FACTORY-Egress-A -j DROP\nCOMMIT\n"));
    }

    // ---------------------------------------------------------------- fake runner + protocol

    struct FakeCall {
        program: String,
        args: Vec<String>,
        stdin: Option<String>,
    }

    /// Scripted runner: responses match on the argv prefix (joined); a
    /// miss is a test failure via panic (the script must cover the
    /// protocol), and every call is recorded for argv-for-argv assertions.
    struct FakeRunner {
        script: Vec<(Vec<String>, RunOutput)>,
        calls: Vec<FakeCall>,
    }

    impl FakeRunner {
        fn new() -> Self {
            FakeRunner {
                script: Vec::new(),
                calls: Vec::new(),
            }
        }
        fn on(&mut self, argv: &[&str], out: RunOutput) -> &mut Self {
            self.script
                .push((argv.iter().map(|s| s.to_string()).collect(), out));
            self
        }
        fn calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls
                .iter()
                .map(|c| (c.program.clone(), c.args.clone()))
                .collect()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &mut self,
            program: &str,
            args: &[&str],
            stdin: Option<&str>,
        ) -> Result<RunOutput, ExecError> {
            let argv: Vec<String> = std::iter::once(program.to_string())
                .chain(args.iter().map(|s| s.to_string()))
                .collect();
            self.calls.push(FakeCall {
                program: program.to_string(),
                args: args.iter().map(|s| s.to_string()).collect(),
                stdin: stdin.map(str::to_string),
            });
            for (prefix, out) in &self.script {
                if argv.len() >= prefix.len() && argv[..prefix.len()] == prefix[..] {
                    return Ok(out.clone());
                }
            }
            panic!("FakeRunner: unscripted call: {argv:?}");
        }
    }

    fn ok(stdout: &str) -> RunOutput {
        RunOutput {
            code: Some(0),
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }
    fn fail(stderr: &str) -> RunOutput {
        RunOutput {
            code: Some(1),
            stdout: String::new(),
            stderr: stderr.to_string(),
        }
    }

    const LIVE_A: &str = "\
-A FACTORY-Egress-A -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
-A FACTORY-Egress-A -p udp -d 127.0.0.11 --dport 53 -j ACCEPT
-A FACTORY-Egress-A -p tcp -d 127.0.0.11 --dport 53 -j ACCEPT
-A FACTORY-Egress-A -p tcp -d 151.101.1.183 --dport 443 -m comment --comment factory-launch:factory-task2-check0 -j ACCEPT
-A FACTORY-Egress-A -j DROP
";

    fn script_clean_host(f: &mut FakeRunner, live: Option<&str>, running: &str) {
        f.on(&["docker", "ps"], ok(running));
        let docker_user = match live {
            Some("FACTORY-Egress-A") => JUMP_A.to_string(),
            Some("FACTORY-Egress-B") => {
                "-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-B\n".to_string()
            }
            _ => RETURN.to_string(),
        };
        f.on(
            &["iptables", "-t", "filter", "-S", "DOCKER-USER"],
            ok(&docker_user),
        );
        if let Some(chain) = live {
            let listing = match chain {
                "FACTORY-Egress-A" => LIVE_A.to_string(),
                _ => "-A FACTORY-Egress-B -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT\n-A FACTORY-Egress-B -j DROP\n".to_string(),
            };
            f.on(&["iptables", "-t", "filter", "-S", chain], ok(&listing));
        } else {
            // No subnet jump: the sync scans BOTH generations and the
            // legacy chain for running-owned rules (round-2 item 3); on a
            // truly clean host every render fails with "chain does not
            // exist" and the scan skips each.
            for chain in EGRESS_CHAINS.iter().chain([LEGACY_EGRESS_CHAIN].iter()) {
                f.on(
                    &["iptables", "-t", "filter", "-S", chain],
                    fail(&format!("iptables: chain `{chain}` does not exist")),
                );
            }
        }
    }

    #[test]
    fn sync_builds_flips_and_retires_in_order() {
        // Happy path over a live chain (A) with one foreign opening whose
        // owner still runs: B is built atomically, the jump moves to B
        // BEFORE A's jump goes, then A is retired. The order is the fix for
        // the fail-open window (insert before delete) and the last-launcher
        // clobber (foreign carried).
        let mut f = FakeRunner::new();
        script_clean_host(&mut f, Some("FACTORY-Egress-A"), "factory-task2-check0\n");
        f.on(&["iptables-restore", "--noflush"], ok(""));
        f.on(
            &["iptables", "-t", "filter", "-I", "DOCKER-USER", "1"],
            ok(""),
        );
        // Post-insert listing: the new jump plus the old one.
        f.on(
            &["iptables", "-t", "filter", "-S", "DOCKER-USER"],
            ok("-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-B\n-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-A\n"),
        );
        f.on(
            &[
                "iptables",
                "-t",
                "filter",
                "-D",
                "DOCKER-USER",
                "-s",
                "172.30.0.0/16",
                "-j",
                "FACTORY-Egress-A",
            ],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-F", "FACTORY-Egress-A"],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-X", "FACTORY-Egress-A"],
            ok(""),
        );
        let targets = vec![("140.82.112.9".to_string(), 443u16)];
        sync_egress_firewall_with(&mut f, &targets, "factory-task9-implementer-2").expect("sync");
        let calls = f.calls();
        let programs: Vec<&str> = calls
            .iter()
            .map(|(p, _)| p.as_str())
            .zip(
                calls
                    .iter()
                    .map(|(_, a)| a.first().map(String::as_str).unwrap_or_default()),
            )
            .map(|(p, _)| p)
            .collect();
        assert_eq!(
            programs,
            vec![
                "docker",
                "iptables",
                "iptables",
                "iptables-restore",
                "iptables",
                "iptables",
                "iptables",
                "iptables",
                "iptables",
            ],
            "ps, -S DOCKER-USER, -S live, restore, insert, -S DOCKER-USER, delete, -F, -X"
        );
        // The restore body carries the foreign opening AND tags this
        // launch's own — the union, not the overwrite.
        let body = f
            .calls
            .iter()
            .find(|c| c.program == "iptables-restore")
            .expect("restore call")
            .stdin
            .clone()
            .expect("restore stdin");
        assert!(
            body.contains("factory-launch:factory-task2-check0"),
            "{body}"
        );
        assert!(
            body.contains("factory-launch:factory-task9-implementer-2"),
            "{body}"
        );
        assert!(body.contains(":FACTORY-Egress-B"), "spare generation");
    }

    #[test]
    fn sync_carries_nothing_when_no_launch_runs() {
        // The dead-owner leg: the foreign opening vanishes, the launch's
        // own openings remain — deny-by-default re-contracts on the next
        // sync (recorded reconciliation, finding 2).
        let mut f = FakeRunner::new();
        script_clean_host(&mut f, Some("FACTORY-Egress-A"), "");
        f.on(&["iptables-restore", "--noflush"], ok(""));
        f.on(
            &["iptables", "-t", "filter", "-I", "DOCKER-USER", "1"],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-S", "DOCKER-USER"],
            ok("-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-B\n-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-A\n"),
        );
        f.on(
            &[
                "iptables",
                "-t",
                "filter",
                "-D",
                "DOCKER-USER",
                "-s",
                "172.30.0.0/16",
                "-j",
                "FACTORY-Egress-A",
            ],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-F", "FACTORY-Egress-A"],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-X", "FACTORY-Egress-A"],
            ok(""),
        );
        sync_egress_firewall_with(
            &mut f,
            &[("140.82.112.9".into(), 443)],
            "factory-task9-implementer-2",
        )
        .expect("sync");
        let body = f
            .calls
            .iter()
            .find(|c| c.program == "iptables-restore")
            .expect("restore")
            .stdin
            .clone()
            .expect("stdin");
        assert!(
            !body.contains("151.101.1.183"),
            "dead launch dropped: {body}"
        );
        assert!(body.contains("140.82.112.9"), "own openings kept: {body}");
    }

    #[test]
    fn sync_on_a_clean_host_installs_the_first_jump() {
        // No jump yet: nothing to carry, nothing to retire — restore then a
        // single insert; no delete and no -F/-X are issued.
        let mut f = FakeRunner::new();
        script_clean_host(&mut f, None, "");
        f.on(&["iptables-restore", "--noflush"], ok(""));
        f.on(
            &["iptables", "-t", "filter", "-I", "DOCKER-USER", "1"],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-S", "DOCKER-USER"],
            ok("-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-A\n"),
        );
        sync_egress_firewall_with(
            &mut f,
            &[("140.82.112.9".into(), 443)],
            "factory-task1-planner-1",
        )
        .expect("sync");
        let has_delete = f
            .calls()
            .iter()
            .any(|(_, a)| a.get(2).map(String::as_str) == Some("-D"));
        assert!(!has_delete, "nothing stale to delete on a clean host");
        let has_retire = f
            .calls()
            .iter()
            .any(|(_, a)| a.get(2).map(String::as_str) == Some("-X"));
        assert!(!has_retire, "no old chain to retire");
    }

    #[test]
    fn sync_after_a_crashed_flip_converges() {
        // Crash between the insert and the delete: DOCKER-USER holds jumps
        // to BOTH generations (new first). Live = the first; the rebuild
        // retires every jump to the other, including duplicates.
        let mut f = FakeRunner::new();
        f.on(&["docker", "ps"], ok(""));
        f.on(
            &["iptables", "-t", "filter", "-S", "DOCKER-USER"],
            ok("-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-B\n-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-A\n-A DOCKER-USER -j RETURN\n"),
        );
        f.on(
            &["iptables", "-t", "filter", "-S", "FACTORY-Egress-B"],
            ok("-A FACTORY-Egress-B -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT\n-A FACTORY-Egress-B -j DROP\n"),
        );
        f.on(&["iptables-restore", "--noflush"], ok(""));
        f.on(
            &["iptables", "-t", "filter", "-I", "DOCKER-USER", "1"],
            ok(""),
        );
        f.on(
            &[
                "iptables",
                "-t",
                "filter",
                "-D",
                "DOCKER-USER",
                "-s",
                "172.30.0.0/16",
                "-j",
                "FACTORY-Egress-B",
            ],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-F", "FACTORY-Egress-B"],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-X", "FACTORY-Egress-B"],
            ok(""),
        );
        // Live is B (first jump); A is the stale leftover of the crashed
        // flip. The rebuild happens in A, the insert re-points to A, and
        // every jump to the OTHER generation — here the live one that the
        // crash superseded — is deleted once per listed instance.
        let sync = sync_egress_firewall_with(
            &mut f,
            &[("140.82.112.9".into(), 443)],
            "factory-task1-planner-2",
        );
        sync.expect("converged");
        let deletes: Vec<(String, Vec<String>)> = f
            .calls()
            .into_iter()
            .filter(|(_, a)| a.get(2).map(String::as_str) == Some("-D"))
            .collect();
        assert_eq!(
            deletes.len(),
            1,
            "exactly the superseded generation's jumps: {deletes:?}"
        );
        assert!(deletes[0].1.iter().any(|a| a == "FACTORY-Egress-B"));
    }

    #[test]
    fn sync_aborts_before_the_flip_when_restore_fails() {
        // Fail-closed atomicity: if the transaction fails (bad rule, abort)
        // NOTHING after it runs — no jump insert, no delete, no retire.
        // The live chain and its jump are untouched, so the previous set
        // still enforces while the caller refuses the launch.
        let mut f = FakeRunner::new();
        script_clean_host(&mut f, Some("FACTORY-Egress-A"), "");
        f.on(&["iptables-restore", "--noflush"], fail("bad rule line 4"));
        let err = sync_egress_firewall_with(
            &mut f,
            &[("1.2.3.4".into(), 443)],
            "factory-task1-planner-1",
        )
        .expect_err("must fail closed");
        assert!(format!("{err}").contains("bad rule line 4"), "{err}");
        assert!(
            !f.calls()
                .iter()
                .any(|(_, a)| a.get(2).map(String::as_str) == Some("-I")),
            "no flip after a failed build"
        );
        assert!(
            !f.calls()
                .iter()
                .any(|(_, a)| a.get(2).map(String::as_str) == Some("-F")),
            "the live chain is never flushed"
        );
    }

    #[test]
    fn sync_fails_closed_when_the_live_set_is_unreadable() {
        // Reconciliation needs `docker ps`; a failure must abort the sync
        // (carry-unknown would silently keep stale openings), not launch.
        let mut f = FakeRunner::new();
        f.on(
            &["docker", "ps"],
            fail("cannot connect to the Docker daemon"),
        );
        let err = sync_egress_firewall_with(&mut f, &[], "factory-task1-planner-1")
            .expect_err("must fail closed");
        assert!(format!("{err}").contains("Docker daemon"), "{err}");
        assert_eq!(f.calls().len(), 1, "no iptables touched at all");
    }

    #[test]
    fn sync_fails_closed_when_docker_user_is_unreadable() {
        let mut f = FakeRunner::new();
        f.on(&["docker", "ps"], ok(""));
        f.on(
            &["iptables", "-t", "filter", "-S", "DOCKER-USER"],
            fail("chain DOCKER-USER does not exist"),
        );
        sync_egress_firewall_with(&mut f, &[], "factory-task1-planner-1").expect_err("fail closed");
    }

    #[test]
    fn sync_fails_closed_when_the_flip_delete_fails() {
        // The insert landed but the stale jump could not go: that is an
        // error the caller must see (state confusion), even though the new
        // chain already leads.
        let mut f = FakeRunner::new();
        script_clean_host(&mut f, Some("FACTORY-Egress-A"), "");
        f.on(&["iptables-restore", "--noflush"], ok(""));
        f.on(
            &["iptables", "-t", "filter", "-I", "DOCKER-USER", "1"],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-S", "DOCKER-USER"],
            ok("-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-B\n-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-A\n"),
        );
        f.on(
            &[
                "iptables",
                "-t",
                "filter",
                "-D",
                "DOCKER-USER",
                "-s",
                "172.30.0.0/16",
                "-j",
                "FACTORY-Egress-A",
            ],
            fail("Rule exists"),
        );
        sync_egress_firewall_with(&mut f, &[], "factory-task1-planner-1").expect_err("fail closed");
    }

    #[test]
    fn failed_chain_retire_is_not_a_sync_failure() {
        // The jump no longer references the old chain; a leak there is an
        // empty orphan the next sync reclaims — not a launch failure.
        let mut f = FakeRunner::new();
        script_clean_host(&mut f, Some("FACTORY-Egress-A"), "");
        f.on(&["iptables-restore", "--noflush"], ok(""));
        f.on(
            &["iptables", "-t", "filter", "-I", "DOCKER-USER", "1"],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-S", "DOCKER-USER"],
            ok("-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-B\n-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress-A\n"),
        );
        f.on(
            &[
                "iptables",
                "-t",
                "filter",
                "-D",
                "DOCKER-USER",
                "-s",
                "172.30.0.0/16",
                "-j",
                "FACTORY-Egress-A",
            ],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-F", "FACTORY-Egress-A"],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-X", "FACTORY-Egress-A"],
            fail("Chain `FACTORY-Egress-A' already exists"),
        );
        sync_egress_firewall_with(&mut f, &[], "factory-task1-planner-1")
            .expect("leak is not failure");
    }

    #[test]
    fn pending_registry_expires_when_observed_or_after_bound() {
        use std::time::{Duration, Instant};
        let base = Instant::now();
        let mut reg = PendingRegistry::default();
        reg.note("factory-task1-implementer-1", base);
        let alive = reg.take_alive(&HashSet::new(), base + Duration::from_secs(5));
        assert_eq!(
            alive,
            ["factory-task1-implementer-1".to_string()]
                .into_iter()
                .collect(),
            "unobserved, inside the bound: alive"
        );
        // `docker ps` reporting it ends the pending life — permanently.
        let seen: HashSet<String> = ["factory-task1-implementer-1".to_string()]
            .into_iter()
            .collect();
        let alive = reg.take_alive(&seen, base + Duration::from_secs(6));
        assert!(alive.is_empty(), "observed → pruned");
        assert!(
            reg.take_alive(&HashSet::new(), base + Duration::from_secs(7))
                .is_empty(),
            "a pruned entry does not resurrect when a later snapshot misses it"
        );
        // never observed → bounded life; a dead launch stops holding rules.
        reg.note("factory-task2-check0", base);
        let alive = reg.take_alive(
            &HashSet::new(),
            base + Duration::from_secs(PENDING_LAUNCH_MAX_AGE_SECS - 1),
        );
        assert_eq!(alive.len(), 1, "still inside the bound");
        let alive = reg.take_alive(
            &HashSet::new(),
            base + Duration::from_secs(PENDING_LAUNCH_MAX_AGE_SECS + 1),
        );
        assert!(alive.is_empty(), "bound passed → the launch died; drop it");
        // re-note refreshes (relaunch under the same name after prune).
        reg.note("x", base);
        reg.note("x", base + Duration::from_secs(100));
        let alive = reg.take_alive(&HashSet::new(), base + Duration::from_secs(101));
        assert!(alive.contains("x"));
    }

    #[test]
    fn coordinator_sync_carries_a_just_launched_pending_containers_rules() {
        // The interleaving (round-2 item 3): task7's sync committed its
        // rules, its `docker run` has not started yet, and task9's sync
        // now reads a `docker ps` that CANNOT report task7. Without the
        // pending registry task7's tagged opening is classified dead-owner
        // and dropped for the whole life of the container being started.
        let coord = SyncCoordinator::new();
        {
            let mut reg = coord.pending.lock().expect("pending");
            reg.note("factory-task7-reviewer-1", std::time::Instant::now());
        }
        // Live chain now also holds task7's opening (committed by task7's
        // sync) — the rule that must survive this rebuild. Registered
        // FIRST: FakeRunner answers the first matching prefix, and
        // script_clean_host also registers a bare `-S FACTORY-Egress-A`.
        let listing = format!(
            "-A FACTORY-Egress-A -p tcp -d 203.0.113.7 --dport 443 -m comment --comment factory-launch:factory-task7-reviewer-1 -j ACCEPT\n{LIVE_A}"
        );
        let mut f = FakeRunner::new();
        f.on(
            &["iptables", "-t", "filter", "-S", "FACTORY-Egress-A"],
            ok(&listing),
        );
        script_clean_host(
            &mut f,
            Some("FACTORY-Egress-A"),
            "factory-task2-check0\nfactory-task9-implementer-2\n",
        );
        f.on(&["iptables-restore", "--noflush"], ok(""));
        f.on(
            &["iptables", "-t", "filter", "-I", "DOCKER-USER", "1"],
            ok(""),
        );
        f.on(
            &[
                "iptables",
                "-t",
                "filter",
                "-D",
                "DOCKER-USER",
                "-s",
                "172.30.0.0/16",
                "-j",
                "FACTORY-Egress-A",
            ],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-F", "FACTORY-Egress-A"],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-X", "FACTORY-Egress-A"],
            ok(""),
        );
        coord
            .sync(
                &mut f,
                &[("140.82.112.9".into(), 443)],
                "factory-task9-implementer-2",
            )
            .expect("sync");
        let body = f
            .calls
            .iter()
            .find(|c| c.program == "iptables-restore")
            .expect("restore")
            .stdin
            .clone()
            .expect("stdin");
        assert!(
            body.contains("factory-launch:factory-task7-reviewer-1"),
            "pending container's opening carried: {body}"
        );
        assert!(
            body.contains("factory-launch:factory-task9-implementer-2"),
            "own openings: {body}"
        );
        // Control: the isolated entry (empty pending) drops exactly that
        // rule under the same scripted snapshot — proving the carry is the
        // pending registry, not `docker ps`.
        let mut g = FakeRunner::new();
        g.on(
            &["iptables", "-t", "filter", "-S", "FACTORY-Egress-A"],
            ok(&listing),
        );
        script_clean_host(
            &mut g,
            Some("FACTORY-Egress-A"),
            "factory-task2-check0\nfactory-task9-implementer-2\n",
        );
        g.on(&["iptables-restore", "--noflush"], ok(""));
        g.on(
            &["iptables", "-t", "filter", "-I", "DOCKER-USER", "1"],
            ok(""),
        );
        g.on(
            &[
                "iptables",
                "-t",
                "filter",
                "-D",
                "DOCKER-USER",
                "-s",
                "172.30.0.0/16",
                "-j",
                "FACTORY-Egress-A",
            ],
            ok(""),
        );
        g.on(
            &["iptables", "-t", "filter", "-F", "FACTORY-Egress-A"],
            ok(""),
        );
        g.on(
            &["iptables", "-t", "filter", "-X", "FACTORY-Egress-A"],
            ok(""),
        );
        sync_egress_firewall_with(
            &mut g,
            &[("140.82.112.9".into(), 443)],
            "factory-task9-implementer-2",
        )
        .expect("isolated sync");
        let iso_body = g
            .calls
            .iter()
            .find(|c| c.program == "iptables-restore")
            .expect("restore")
            .stdin
            .clone()
            .expect("stdin");
        assert!(
            !iso_body.contains("factory-launch:factory-task7-reviewer-1"),
            "without pending state the same snapshot drops the rule: {iso_body}"
        );
        // The coordinator also noted THIS launch on success (task7's note
        // legitimately survives — it is unobserved and inside the bound).
        let left = coord.pending.lock().expect("pending");
        assert!(left
            .entries
            .iter()
            .any(|(n, _)| n == "factory-task9-implementer-2"));
    }

    #[test]
    fn no_live_jump_scans_both_generations_for_running_owned_rules() {
        // live=None is NOT "nothing to carry": a generation built by a
        // sync that crashed before its insert still holds live launches'
        // openings. Here generation B exists (jump absent) with task2's
        // running-owned rule; the rebuild must carry it.
        let mut f = FakeRunner::new();
        f.on(&["docker", "ps"], ok("factory-task2-check0\n"));
        f.on(
            &["iptables", "-t", "filter", "-S", "DOCKER-USER"],
            ok(RETURN),
        );
        f.on(
            &["iptables", "-t", "filter", "-S", "FACTORY-Egress-A"],
            fail("iptables: chain `FACTORY-Egress-A' does not exist"),
        );
        f.on(
            &["iptables", "-t", "filter", "-S", "FACTORY-Egress-B"],
            ok("-A FACTORY-Egress-B -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT\n-A FACTORY-Egress-B -p tcp -d 151.101.1.183 --dport 443 -m comment --comment factory-launch:factory-task2-check0 -j ACCEPT\n-A FACTORY-Egress-B -j DROP\n"),
        );
        f.on(
            &["iptables", "-t", "filter", "-S", "FACTORY-Egress"],
            fail("iptables: chain `FACTORY-Egress' does not exist"),
        );
        f.on(&["iptables-restore", "--noflush"], ok(""));
        f.on(
            &["iptables", "-t", "filter", "-I", "DOCKER-USER", "1"],
            ok(""),
        );
        sync_egress_firewall_with(
            &mut f,
            &[("140.82.112.9".into(), 443)],
            "factory-task1-planner-1",
        )
        .expect("sync");
        // spare for live=None is generation 0 (A): the body rebuilds A and
        // carries B's running-owned opening into it.
        let body = f
            .calls
            .iter()
            .find(|c| c.program == "iptables-restore")
            .expect("restore")
            .stdin
            .clone()
            .expect("stdin");
        assert!(
            body.starts_with("*filter\n:FACTORY-Egress-A "),
            "spare is A: {body}"
        );
        assert!(
            body.contains("factory-launch:factory-task2-check0"),
            "unjumped generation's running-owned rule carried: {body}"
        );
        // No subnet jump existed → nothing stale to delete, nothing to retire.
        let has_delete = f
            .calls()
            .iter()
            .any(|(_, a)| a.get(2).map(String::as_str) == Some("-D"));
        assert!(!has_delete, "{:?}", f.calls());
        let has_retire = f
            .calls()
            .iter()
            .any(|(_, a)| a.get(2).map(String::as_str) == Some("-X"));
        assert!(
            !has_retire,
            "legacy absent: nothing retired: {:?}",
            f.calls()
        );
    }

    #[test]
    fn legacy_chain_rules_carry_and_its_husk_retires_once() {
        // Round-1 host mid-upgrade: the legacy `FACTORY-Egress` chain still
        // carries its subnet jump and a running launch's rule. The sync
        // must (a) carry the running-owned rule into the new generation,
        // (b) delete the legacy subnet jump, (c) flush + delete the husk —
        // and never treat legacy as a live generation (spare stays A).
        let mut f = FakeRunner::new();
        f.on(&["docker", "ps"], ok("factory-task4-implementer-1\n"));
        f.on(
            &["iptables", "-t", "filter", "-S", "DOCKER-USER"],
            ok("-A DOCKER-USER -s 172.30.0.0/16 -j FACTORY-Egress\n-A DOCKER-USER -j RETURN\n"),
        );
        // live=None (legacy is not a generation) → both generations scanned.
        f.on(
            &["iptables", "-t", "filter", "-S", "FACTORY-Egress-A"],
            fail("iptables: chain `FACTORY-Egress-A' does not exist"),
        );
        f.on(
            &["iptables", "-t", "filter", "-S", "FACTORY-Egress-B"],
            fail("iptables: chain `FACTORY-Egress-B' does not exist"),
        );
        f.on(
            &["iptables", "-t", "filter", "-S", "FACTORY-Egress"],
            ok("-A FACTORY-Egress -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT\n-A FACTORY-Egress -p tcp -d 198.51.100.9 --dport 443 -m comment --comment factory-launch:factory-task4-implementer-1 -j ACCEPT\n-A FACTORY-Egress -j DROP\n"),
        );
        f.on(&["iptables-restore", "--noflush"], ok(""));
        f.on(
            &["iptables", "-t", "filter", "-I", "DOCKER-USER", "1"],
            ok(""),
        );
        f.on(
            &[
                "iptables",
                "-t",
                "filter",
                "-D",
                "DOCKER-USER",
                "-s",
                "172.30.0.0/16",
                "-j",
                "FACTORY-Egress",
            ],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-F", "FACTORY-Egress"],
            ok(""),
        );
        f.on(
            &["iptables", "-t", "filter", "-X", "FACTORY-Egress"],
            ok(""),
        );
        sync_egress_firewall_with(
            &mut f,
            &[("140.82.112.9".into(), 443)],
            "factory-task5-implementer-1",
        )
        .expect("sync");
        let body = f
            .calls
            .iter()
            .find(|c| c.program == "iptables-restore")
            .expect("restore")
            .stdin
            .clone()
            .expect("stdin");
        assert!(
            body.contains("198.51.100.9"),
            "legacy running-owned opening carried into the new generation: {body}"
        );
        assert!(
            body.contains("factory-launch:factory-task4-implementer-1"),
            "{body}"
        );
        let calls = f.calls();
        assert!(
            calls.iter().any(|(_, a)| a
                .windows(3)
                .any(|w| w[0] == *"-D" && w[1] == *"DOCKER-USER" && w[2] == *"-s")
                && a.last().map(String::as_str) == Some("FACTORY-Egress")),
            "legacy subnet jump deleted: {calls:?}"
        );
        let retires: Vec<Vec<String>> = calls
            .iter()
            .filter(|(_, a)| {
                a.get(2).map(String::as_str) == Some("-F")
                    || a.get(2).map(String::as_str) == Some("-X")
            })
            .map(|(_, a)| a.clone())
            .collect();
        assert_eq!(
            retires.len(),
            2,
            "legacy husk flush + delete, and nothing else (no generation retire): {retires:?}"
        );
        assert!(retires
            .iter()
            .all(|a| a.last().map(String::as_str) == Some("FACTORY-Egress")));
    }

    #[test]
    fn running_set_is_exact_prefix() {
        // The docker filter is substring-matched; the set keeps only exact
        // factory-task names (a foreign container named `myfactory-taskX`
        // never owns a rule).
        let mut f = FakeRunner::new();
        f.on(
            &["docker", "ps"],
            ok("factory-task1-check0\nweirdfactory-task9-old\nfactory-task2-implementer-1\n"),
        );
        let set = running_task_containers(&mut f).expect("set");
        assert_eq!(
            set,
            [
                "factory-task1-check0".to_string(),
                "factory-task2-implementer-1".to_string()
            ]
            .into_iter()
            .collect::<HashSet<String>>()
        );
    }

    // ---------------------------------------------------------------- network pin

    #[test]
    fn existing_network_is_verified_against_the_pinned_subnet() {
        // Finding 3 regression: inspect-success is NOT success — the
        // subnet must equal the pin or the launch is refused.
        let mut f = FakeRunner::new();
        f.on(
            &["docker", "network", "inspect", "factory-task-net"],
            ok("id\n"),
        );
        f.on(
            &["docker", "network", "inspect", "--format"],
            ok("172.30.0.0/16\n"),
        );
        ensure_task_network_with(&mut f).expect("pinned");
    }

    #[test]
    fn foreign_subnet_network_refuses_the_launch() {
        // The green-daemon silent hole: `factory-task-net` exists with a
        // foreign subnet, the `-s 172.30.0.0/16` jump matches nothing, and
        // ALL task traffic is unpoliced. The inspect must catch it and no
        // create may be attempted (docker would not replace an existing
        // network anyway).
        let mut f = FakeRunner::new();
        f.on(
            &["docker", "network", "inspect", "factory-task-net"],
            ok("id\n"),
        );
        f.on(
            &["docker", "network", "inspect", "--format"],
            ok("172.31.0.0/16\n"),
        );
        let err = ensure_task_network_with(&mut f).expect_err("foreign pin");
        assert!(format!("{err}").contains("UNPOLICED"), "{err}");
        assert!(
            !f.calls()
                .iter()
                .any(|(_, a)| a.get(1).map(String::as_str) == Some("create")),
            "no create behind an existing network"
        );
    }

    #[test]
    fn multi_subnet_network_refuses_the_launch() {
        // More than one IPAM subnet: the firewall polices only part of the
        // traffic — the same hole in disguise.
        let mut f = FakeRunner::new();
        f.on(
            &["docker", "network", "inspect", "factory-task-net"],
            ok("id\n"),
        );
        f.on(
            &["docker", "network", "inspect", "--format"],
            ok("172.30.0.0/16 172.31.0.0/16\n"),
        );
        ensure_task_network_with(&mut f).expect_err("split pin");
    }

    #[test]
    fn missing_network_is_created_with_the_pinned_subnet() {
        let mut f = FakeRunner::new();
        f.on(
            &["docker", "network", "inspect", "factory-task-net"],
            fail("Error: No such network"),
        );
        f.on(&["docker", "network", "create"], ok("abcd\n"));
        ensure_task_network_with(&mut f).expect("created");
        let calls = f.calls();
        let (_, args) = calls
            .iter()
            .find(|(_, a)| a.get(1).map(String::as_str) == Some("create"))
            .expect("create call");
        let subnet_at = args.iter().position(|a| a == "--subnet").expect("--subnet");
        assert_eq!(args[subnet_at + 1], TASK_NETWORK_SUBNET);
    }

    #[test]
    fn create_race_confirms_the_pin() {
        // "already exists" from the create means another launcher created
        // it in between — confirm its subnet, never assume it is ours.
        let mut f = FakeRunner::new();
        f.on(
            &["docker", "network", "inspect", "factory-task-net"],
            fail("Error: No such network"),
        );
        f.on(
            &["docker", "network", "create"],
            fail("Error response from daemon: network with name factory-task-net already exists"),
        );
        f.on(
            &["docker", "network", "inspect", "--format"],
            ok("172.30.0.0/16\n"),
        );
        ensure_task_network_with(&mut f).expect("raced, verified");
        // …and the verify failing still refuses the launch.
        let mut g = FakeRunner::new();
        g.on(
            &["docker", "network", "inspect", "factory-task-net"],
            fail("gone"),
        );
        g.on(&["docker", "network", "create"], fail("already exists"));
        g.on(
            &["docker", "network", "inspect", "--format"],
            ok("10.0.0.0/24\n"),
        );
        g.ensure_err();
    }

    trait EnsureErr {
        fn ensure_err(&mut self);
    }
    impl EnsureErr for FakeRunner {
        fn ensure_err(&mut self) {
            ensure_task_network_with(self).expect_err("foreign pin after race");
        }
    }

    #[test]
    fn subnet_read_failure_is_fail_closed() {
        let mut f = FakeRunner::new();
        f.on(
            &["docker", "network", "inspect", "factory-task-net"],
            ok("id\n"),
        );
        f.on(
            &["docker", "network", "inspect", "--format"],
            fail("daemon exploded"),
        );
        ensure_task_network_with(&mut f).expect_err("cannot read = cannot trust");
    }
}
