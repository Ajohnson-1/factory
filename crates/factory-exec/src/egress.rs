//! The M4 egress firewall (11A §2 Network row, §3: per-role egress is
//! deny-by-default and mechanical — nothing here consults a verdict).
//!
//! Task containers join [`crate::TASK_NETWORK`] (subnet
//! [`crate::TASK_NETWORK_SUBNET`]). Docker's nftables backend forwards their
//! traffic through the host's `DOCKER-USER` chain (live-verified on the
//! host: docker 29 nftables backend, `iptables`-nft manipulation from the
//! daemon container, which shares the host netns with `NET_ADMIN`,
//! compose.yaml). The chain [`EGRESS_CHAIN`] implements the default-drop:
//!
//! ```text
//! DOCKER-USER:  -s 172.30.0.0/16 -j FACTORY-Egress      (inserted at position 1)
//! FACTORY-Egress:
//!   -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT (replies, not new paths)
//!   -p udp --dport 53 -j ACCEPT                          (DNS: resolve, not exfiltrate)
//!   -p tcp --dport 53 -j ACCEPT
//!   -p tcp -d <ip> --dport <port> -j ACCEPT              (one per resolved target)
//!   -j DROP                                              (deny-by-default)
//! ```
//!
//! Design facts pinned by the host probe (M4 baseline + orchestrator smoke
//! test), each enforced mechanically below:
//! - The model endpoint and every declared destination open ONLY the
//!   resolved `(ip, port)` pairs. `resolve_egress` opens EVERY address
//!   `ToSocketAddrs` returns for a host — github.com answers with four A
//!   records and clients pick any, so first-IP-only failed the live probe.
//! - The chain is rebuilt (flush, then re-add) before every launch: the
//!   daemon may restart against a clean host, and a stale rule must never
//!   be load-bearing.
//! - DNS stays open on purpose: resolution is a read of public records, not
//!   an egress path (an agent resolving a name it cannot reach exfiltrates
//!   a label at most; the DROP on tcp keeps the blast radius there).
//!
//! The impure functions (docker/iptables spawns) are exercised by the
//! exit-run proofs; the unit tests here stay pure — [`firewall_rules`] and
//! the resolution helpers are asserted argv-for-argv.

use std::collections::HashSet;
use std::net::ToSocketAddrs;
use std::process::{Command, Stdio};

use crate::{ExecError, TaskSpec, BASELINE_EGRESS, TASK_NETWORK, TASK_NETWORK_SUBNET};

/// The deny-by-default egress chain in the `filter` table, reached from
/// `DOCKER-USER` for task-subnet traffic only (11A §2 Network row).
pub const EGRESS_CHAIN: &str = "FACTORY-Egress";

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
/// destination (exit run (a) caught this: `github.com` answered 140.82.114.3
/// while the chain held the addresses an earlier query returned). The union
/// of repeated rounds is the full record set; the quiet-round stop rule
/// makes the common single-record case one query and the cap bounds the
/// pathological one.
pub fn resolve_to_convergence(
    mut lookup: impl FnMut() -> Result<Vec<String>, String>,
    max_rounds: usize,
) -> Result<Vec<String>, String> {
    let mut union: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for _ in 0..max_rounds {
        let round = lookup()?;
        let grew = round.iter().any(|ip| !seen.contains(ip));
        for ip in round {
            if seen.insert(ip.clone()) {
                union.push(ip);
            }
        }
        if !grew {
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
    // The host's own resolver must be reachable for this to run at all;
    // std's getaddrinfo reads /etc/resolv.conf directly (the daemon shares
    // the host netns, compose.yaml `network_mode: host`).
    let mut resolved = Vec::new();
    for (host, port) in declared {
        // The host's own resolver must be reachable for this to run at all;
        // std's getaddrinfo reads /etc/resolv.conf directly (the daemon shares
        // the host netns, compose.yaml `network_mode: host`). Resolution
        // repeats until the answer set converges (see
        // [`resolve_to_convergence`] for why one query is not enough).
        let ips = resolve_to_convergence(|| resolve_host_v4(&host, port), RESOLVE_MAX_ROUNDS)
            .map_err(ExecError::Docker)?;
        // IPv4 only: the task bridge carries no IPv6 (containers get no v6
        // route), and `iptables` ip-family rules reject v6 literals — the
        // firewall judges exactly the traffic the container can send.
        // A host that answers with v6 records only is unreachable from the
        // sandbox even if allowlisted, so it is a policy mistake: fail hard.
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

/// The pure iptables-argv builder, one argv per row, executed top to bottom
/// by [`sync_egress_firewall`] against `iptables` (the nft backend). Every
/// rule targets the `filter` table explicitly — the chain must survive even
/// if a future caller changes iptables' default table.
///
/// Execution protocol (deterministic, asserted test-for-argv):
/// - The `-N FACTORY-Egress` create is tolerated to fail with "already
///   exists" (idempotent rebuild; the chain may persist from the last
///   launch).
/// - The `-C DOCKER-USER ...` row is a guard: when it exits `0` the jump is
///   already installed and the immediately following `-I DOCKER-USER 1 ...`
///   append is skipped (re-inserting a present jump would churn rule
///   order). Non-zero means absent ⇒ the insert runs. Live-verified shape:
///   the jump belongs at DOCKER-USER position 1 so task traffic is judged
///   before anything else the host chains do to it.
/// - Everything else must exit 0; any other failure aborts with
///   [`ExecError::Docker`] (fail-closed — the caller must not launch).
///
/// The final `-j DROP` is the point of the whole chain: anything not
/// established/related, DNS, or an explicitly resolved `(ip, port)` never
/// leaves the task subnet (11A §2 "deny-by-default").
pub fn firewall_rules(targets: &[ResolvedTarget]) -> Vec<Vec<String>> {
    let jump = |op: &str| -> Vec<String> {
        vec![
            "-t".into(),
            "filter".into(),
            op.into(),
            "DOCKER-USER".into(),
            "-s".into(),
            TASK_NETWORK_SUBNET.into(),
            "-j".into(),
            EGRESS_CHAIN.into(),
        ]
    };
    let chain = |op: &str, rest: &[&str]| -> Vec<String> {
        let mut v = vec!["-t".into(), "filter".into(), op.into()];
        v.push(EGRESS_CHAIN.into());
        v.extend(rest.iter().map(|s| s.to_string()));
        v
    };
    let mut rules = vec![
        // Rebuild, never assume: create-if-missing then flush, so a clean
        // host and a daemon restart both converge to the same chain.
        chain("-N", &[]),
        chain("-F", &[]),
        // The subnet-scoped jump, inserted at DOCKER-USER position 1 and
        // guarded so re-sync is a no-op on rule order.
        jump("-C"),
        jump("-I"),
        // Replies to outbound connections and DNS resolution; everything
        // else must name an explicit target below.
        chain(
            "-A",
            &[
                "-m",
                "conntrack",
                "--ctstate",
                "ESTABLISHED,RELATED",
                "-j",
                "ACCEPT",
            ],
        ),
        chain("-A", &["-p", "udp", "--dport", "53", "-j", "ACCEPT"]),
        chain("-A", &["-p", "tcp", "--dport", "53", "-j", "ACCEPT"]),
    ];
    for (ip, port) in targets {
        rules.push(chain(
            "-A",
            &[
                "-p",
                "tcp",
                "-d",
                ip.as_str(),
                "--dport",
                &port.to_string(),
                "-j",
                "ACCEPT",
            ],
        ));
    }
    rules.push(chain("-A", &["-j", "DROP"]));
    rules
}

/// Run one iptables argv, capturing both streams (never inherit: a task
/// launch owns this process's stdio, and `wait_with_output`-style capture
/// is what the crate's launch path already proved, live runs 4-6).
fn iptables(args: &[String]) -> Result<std::process::Output, ExecError> {
    let mut cmd = Command::new("iptables");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.spawn()
        .map_err(|e| ExecError::Docker(format!("spawn iptables: {e}")))?
        .wait_with_output()
        .map_err(|e| ExecError::Docker(format!("wait iptables: {e}")))
}

/// Install the deny-by-default chain for `targets` (idempotent, per the
/// protocol documented on [`firewall_rules`]): the rules are rebuilt from
/// scratch on every call, the jump is guarded, and any unexplained iptables
/// failure aborts — a half-installed firewall must never gate a launch
/// open.
pub fn sync_egress_firewall(targets: &[ResolvedTarget]) -> Result<(), ExecError> {
    let rules = firewall_rules(targets);
    let mut skip_next = false;
    for rule in &rules {
        if skip_next {
            skip_next = false;
            continue;
        }
        let output = iptables(rule)?;
        let op = rule.get(2).map(String::as_str).unwrap_or_default();
        if output.status.success() {
            // A satisfied -C guard skips the insert that would duplicate it.
            skip_next = op == "-C";
            continue;
        }
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let err = stderr.trim().to_string();
        match op {
            // Idempotent create.
            "-N" if err.to_ascii_lowercase().contains("already exists") => {}
            // The -C guard failing means "jump absent": fall through to the
            // insert, which this loop runs next.
            "-C" => {}
            _ => {
                return Err(ExecError::Docker(format!(
                    "iptables {}: {err}",
                    rule.join(" ")
                )))
            }
        }
    }
    Ok(())
}

/// Make sure [`TASK_NETWORK`] exists with the pinned subnet, so container
/// traffic traverses the firewall's source range. Inspect-or-create via the
/// mounted socket (siblings, never nested — same path rule as every docker
/// call in this crate). A create racing another launcher ("already exists")
/// is success: the inspect that just failed may have raced the create, and
/// the next launch's inspect confirms the subnet pin.
pub fn ensure_task_network() -> Result<(), ExecError> {
    let inspect = Command::new("docker")
        .args(["network", "inspect", TASK_NETWORK])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| ExecError::Docker(format!("spawn docker: {e}")))?;
    if inspect.success() {
        return Ok(());
    }
    let create = Command::new("docker")
        .args([
            "network",
            "create",
            "--driver",
            "bridge",
            "--subnet",
            TASK_NETWORK_SUBNET,
            TASK_NETWORK,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ExecError::Docker(format!("spawn docker: {e}")))?
        .wait_with_output()
        .map_err(|e| ExecError::Docker(format!("wait docker: {e}")))?;
    if create.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&create.stderr).into_owned();
    if stderr.to_ascii_lowercase().contains("already exists") {
        return Ok(());
    }
    Err(ExecError::Docker(format!(
        "docker network create {TASK_NETWORK}: {}",
        stderr.trim()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exit run (a) regression: GitHub rotates its A record one address per
    /// query, so a single resolution allowlists 1 of 4 and the container
    /// intermittently cannot reach its own declared egress. Convergence must
    /// collect the full rotation, stop after the first quiet round, respect
    /// the cap, and propagate resolver errors.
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
        assert_eq!(i, 5, "four growth rounds + one quiet round: {i}");
    }

    #[test]
    fn single_answer_needs_one_round() {
        let mut calls = 0usize;
        let got = resolve_to_convergence(
            || Ok(vec!["151.101.130.137".to_string()]).inspect(|_| calls += 1),
            12,
        )
        .expect("resolve");
        assert_eq!(got, vec!["151.101.130.137".to_string()]);
        assert_eq!(calls, 2, "the quiet second round is the stop rule");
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
    fn firewall_rules_are_the_exact_chain() {
        // Two targets (baseline github IPv4 + a registry IPv4) → the full
        // deterministic chain, argv for argv. The jump is guarded by -C and
        // inserted at position 1 (live-verified shape); DNS is open both
        // transports; every target is a named (-d ip --dport port) ACCEPT;
        // the chain ends in DROP (deny-by-default, 11A §2).
        let targets = vec![
            ("140.82.112.9".to_string(), 443u16),
            ("151.101.1.183".to_string(), 443u16),
        ];
        assert_eq!(
            firewall_rules(&targets),
            vec![
                vec!["-t", "filter", "-N", "FACTORY-Egress"],
                vec!["-t", "filter", "-F", "FACTORY-Egress"],
                vec![
                    "-t",
                    "filter",
                    "-C",
                    "DOCKER-USER",
                    "-s",
                    "172.30.0.0/16",
                    "-j",
                    "FACTORY-Egress",
                ],
                vec![
                    "-t",
                    "filter",
                    "-I",
                    "DOCKER-USER",
                    "-s",
                    "172.30.0.0/16",
                    "-j",
                    "FACTORY-Egress",
                ],
                vec![
                    "-t",
                    "filter",
                    "-A",
                    "FACTORY-Egress",
                    "-m",
                    "conntrack",
                    "--ctstate",
                    "ESTABLISHED,RELATED",
                    "-j",
                    "ACCEPT",
                ],
                vec![
                    "-t",
                    "filter",
                    "-A",
                    "FACTORY-Egress",
                    "-p",
                    "udp",
                    "--dport",
                    "53",
                    "-j",
                    "ACCEPT",
                ],
                vec![
                    "-t",
                    "filter",
                    "-A",
                    "FACTORY-Egress",
                    "-p",
                    "tcp",
                    "--dport",
                    "53",
                    "-j",
                    "ACCEPT",
                ],
                vec![
                    "-t",
                    "filter",
                    "-A",
                    "FACTORY-Egress",
                    "-p",
                    "tcp",
                    "-d",
                    "140.82.112.9",
                    "--dport",
                    "443",
                    "-j",
                    "ACCEPT",
                ],
                vec![
                    "-t",
                    "filter",
                    "-A",
                    "FACTORY-Egress",
                    "-p",
                    "tcp",
                    "-d",
                    "151.101.1.183",
                    "--dport",
                    "443",
                    "-j",
                    "ACCEPT",
                ],
                vec!["-t", "filter", "-A", "FACTORY-Egress", "-j", "DROP",],
            ]
            .into_iter()
            .map(|r| r.iter().map(|s| s.to_string()).collect::<Vec<_>>())
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn empty_targets_still_drop_everything() {
        // Zero resolved targets is a valid deny-all sync: the chain keeps
        // replies + DNS and DROPs every new path.
        let rules = firewall_rules(&[]);
        assert_eq!(rules.len(), 8);
        assert_eq!(
            rules
                .last()
                .expect("chain")
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["-t", "filter", "-A", "FACTORY-Egress", "-j", "DROP"]
        );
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
}
