//! `factory` — the single human surface. Runs as a container against the
//! shared SQLite volume (the daemon owns the DB; writes here are append-only
//! events). Interactive flows (`run`, `answer`) stream over the mounted TTY.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Interactive-run lease TTL (14A v2): refreshed every 30 s while the run
/// drives; a crashed run's lease expires and the daemon takes over.
const CLI_LEASE_TTL_SECS: i64 = 300;

use chrono::Utc;
use clap::{Parser, Subcommand};
use factory_agent::OmpAdapter;
use factory_core::agent_readiness::{AgentReadiness, ReadinessAxes, ReadinessFacts};
use factory_core::event::{Recorded, TaskEvent};
use factory_core::finding::FindingClass;
use factory_core::repo::{
    find, load_settings, parse_registry, schedulable, DeployCfg, RepoConfig,
    DEFAULT_OUTCOME_WATCH_DAYS,
};
use factory_core::state::TaskState;
use factory_deploy::config::{expand_tilde, ConfigError, Driver};
use factory_deploy::ssh::{LocalRunner, Runner, SshRunner};
use factory_deploy::{
    build_ref, deploy_sha, rollback, self_deploy, self_rollback, verify_deploy, DeploySpec,
};
use factory_exec::DockerSandbox;
use factory_git::{remove_worktree, worktree_path};
use factory_github::GitHub;
use factory_orchestrator::effective_spec;
use factory_orchestrator::flow::{run_task, Deps};
use factory_orchestrator::worker::{DaemonExit, Worker, DAEMON_RESTART_EXIT};
use factory_store::{actor_id, ForemanAnswer, Store, StoreError, TaskRow};
use factory_verify::readiness;

#[derive(Parser)]
#[command(
    name = "factory",
    version,
    about = "poop factory: prompt in, reviewed CI-green PR out"
)]
struct Cli {
    /// Shared SQLite store (default: $FACTORY_DB, /var/lib/factory/
    /// factory.sqlite3, then ./factory.sqlite3 — first existing wins).
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Submit a task; plan questions and approval happen in this terminal.
    /// On approval the daemon takes over the implementation.
    Run {
        prompt: String,
        #[arg(long)]
        repo: String,
        /// Repo registry TOML (default: $FACTORY_CONFIG, /opt/factory/config/
        /// repos.toml, then ./config/repos.toml — first existing wins).
        #[arg(long)]
        config: Option<PathBuf>,
        /// File holding the GitHub API token (default: /run/secrets/github_token,
        /// then $GITHUB_TOKEN).
        #[arg(long)]
        token_file: Option<PathBuf>,
        /// ssh deploy key for daemon-side pushes (default:
        /// /run/secrets/discordmod_deploy_key, then ~/.ssh/discordmod_deploy_key).
        #[arg(long)]
        deploy_key: Option<PathBuf>,
        /// ssh known_hosts for the push remote (default:
        /// /run/secrets/discordmod_known_hosts, then /dev/null).
        #[arg(long)]
        known_hosts: Option<PathBuf>,
        /// Role prompt directory (default: /opt/factory/prompts, then ./prompts).
        #[arg(long)]
        prompts_dir: Option<PathBuf>,
        /// Trace output directory (default: /var/lib/factory/traces, then
        /// ./factory-traces; created).
        #[arg(long)]
        traces_dir: Option<PathBuf>,
    },
    /// Approve the pending plan version of a task (binds to its hash).
    Approve { task: u64 },
    /// Answer a pending agent question.
    Answer { task: u64, text: Option<String> },
    /// Resolve an escalated task: resume returns it to the state it escalated
    /// from (the daemon re-dispatches); abandon rejects it terminally.
    Escalate {
        task: u64,
        /// Abandon (Rejected) instead of resume.
        #[arg(long)]
        abandon: bool,
    },
    /// Ack all pending security escalations on a task; an Escalated task
    /// resumes from the state it parked in.
    Ack { task: u64 },
    /// Open the missing PR for a ResultsGate-parked task (15A §5.2): the
    /// human confirm act. Records `PrOpenConfirmed` on the Escalated row —
    /// the daemon's confirm path then pushes the branch's committed work
    /// and opens the PR through the unchanged gate tail (no agent
    /// re-dispatch, no gate bypass). A non-Escalated row is refused.
    OpenPr { task: u64 },
    /// Confirm that a PR on the factory's own repo was already merged:
    /// records `PrMergedConfirmed`, moves any non-terminal row to the
    /// poll-only merge lane, and lets the daemon verify the recorded head
    /// before applying the merged closeout. Terminal rows and rows without
    /// a recorded PR head are refused without writing an event.
    MergeConfirm { task: u64 },
    /// Human override on a review finding (8A §2 false-positive call).
    Finding {
        /// Findings row id (the number the review digest prints).
        id: i64,
        #[command(subcommand)]
        verdict: FindingVerdict,
    },
    /// Tasks, states, and what is waiting on the human.
    Status,
    /// Agent-readiness score (gap P2.8): the deterministic 4-axis count
    /// per registered repo — registry checks, required_checks, runner
    /// reproducibility, onboarding docs. Default pins the baseline to
    /// `eval/readiness.json` (commit it to pin); `--check` is the
    /// read-only degradation gate (exit 0 at/above the pinned baseline,
    /// 1 on DEGRADED/UNPINNED/STALE). No store involvement.
    Readiness {
        /// Read-only gate: never writes; nonzero exit on any repo below
        /// its pinned baseline.
        #[arg(long)]
        check: bool,
        /// Repo registry TOML (same `pick` ladder as `run --config`).
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Live read-only task board.
    Tui,
    /// Machine-readable exports for operator-side analysis.
    Export {
        #[command(subcommand)]
        dataset: ExportDataset,
    },
    /// Stop all runs and park all tasks; --force signals runs immediately.
    Stop {
        #[arg(long)]
        force: bool,
    },
    /// Freeze the agent, hand the branch to a human; resume hands it back.
    Takeover { task: u64 },
    /// Hand a taken-over task back to the agent; the daemon drives the
    /// restored state and a human-pushed head is picked up by the head
    /// reconciler on the next watch (12A §9).
    Resume { task: u64 },
    /// Cancel a task no other verb can resolve: `factory escalate` needs
    /// an `Escalated` row and `takeover` needs a running branch, but a
    /// half-submitted `Received`/`Planning` row has neither. Appends
    /// `CancelRequested` (12A §2: legal from every non-terminal state) —
    /// the row lands `Cancelled`, terminal; a terminal row is rejected and
    /// the projection never moves. The verb also reaps the task's worktree
    /// (owner decision 2026-12-11): the daemon never revisits a `Cancelled`
    /// row, so the verb that makes it terminal owns the directory; the
    /// branch survives.
    Cancel { task: u64 },
    /// List merged tasks carrying an outcome regression with no follow-up
    /// proposal yet: every observation plus the drafted follow-up prompt
    /// `factory followup <task>` would commit.
    Followups,
    /// Propose a follow-up task for a regressed merged task — the human
    /// approval gate of the outcome loop (gap 11). Creates the task in the
    /// same repo (the daemon plans it next tick; it parks for plan
    /// approval) and appends `FollowUpProposed` to the regressed row
    /// (dedup `followup:<task>`: one proposal per regressed task).
    Followup {
        task: u64,
        /// Repo registry TOML (same `pick` ladder as `run --config`).
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// One host-hygiene sweep (12A §11): the daemon runs this hourly on
    /// its own; the verb is the on-demand handle. Removes stopped and
    /// orphaned `factory-task*` containers and prunes dangling images;
    /// tagged images and other stacks' containers are never touched.
    Cleanup {
        /// Also prune the docker build cache (`docker builder prune` —
        /// the quarterly ops item; costs the next build its cache).
        #[arg(long)]
        build_cache: bool,
    },
    /// Run the orchestrator worker loop (what the daemon container runs).
    Daemon,
    /// Foreman service (docs/specs/15A): the watch-only supervisor loop
    /// (P0) — heartbeat + parked/stalled sweeps into observations. No
    /// subcommand runs the loop forever (what the foreman container
    /// runs); `status`, `pause`, `resume` are the operator verbs.
    Foreman {
        #[command(subcommand)]
        action: Option<ForemanAction>,
    },
    /// Ask the foreman a question (15A §7): writes a `cli`-surface row
    /// into `foreman_questions`, blocks on the answer (the watcher
    /// answers on its next tick; up to 120 s), and prints it. On timeout
    /// the question stays pending — the foreman posts it to Discord when
    /// it answers.
    Ask {
        /// The question text.
        question: String,
        /// Scope the question to one task (the Q&A grounding reads that
        /// task's history first, 15A §7).
        #[arg(long)]
        task: Option<u64>,
    },
    /// Web interface (docs/web-ui.md): dashboards, task actions, settings —
    /// compose-network-internal port 4380 behind Caddy; no published port.
    Web {
        /// Listen port (default 4380).
        #[arg(long, default_value_t = factory_web::DEFAULT_PORT)]
        port: u16,
        /// Repo registry TOML (the board's gate fields + settings seed;
        /// same `pick` ladder as `run --config`).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Role prompt directory (settings seed source; same ladder as
        /// `run --prompts-dir`).
        #[arg(long)]
        prompts_dir: Option<PathBuf>,
        /// Checkout whose eval/judge-report-*.tsv feed the judge block
        /// (read-only; the compose service mounts the factory checkout ro).
        #[arg(long)]
        checkout: Option<PathBuf>,
    },
    /// Run the Discord bridge (docs/specs/14A): the sidecar service that
    /// posts park packets to per-repo channels and turns allowlisted
    /// thread replies/buttons back into store events. Config defaults to
    /// $FACTORY_DISCORD_CONFIG, then /run/secrets/discord-bridge.toml.
    DiscordBridge {
        /// Bridge config TOML (guild, per-repo channels, allowlist).
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// `factory deploy <repo> <stage>` (M5 deploy ownership): the factory,
    /// not a human, drives its deploys. This is a daemon-side/operator-side
    /// privileged op, NEVER a task: the task sandbox sees no docker socket
    /// and no deploy key (11A §2), so the stage runs from this process —
    /// the docker-ssh driver talks ssh to the deploy host, the self driver
    /// runs in place through LocalRunner. Exit codes are the deploy crate's
    /// contract passed through verbatim: 0 ok / 1 remote failure /
    /// 2 config-preflight with ZERO remote calls.
    Deploy {
        /// Registry name of the repo to deploy.
        repo: String,
        /// Repo registry TOML (same `pick` ladder as `run --config`).
        #[arg(long)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        stage: DeployStage,
    },
}

/// The stage `factory deploy <repo> <stage>` runs. Which stages exist is
/// which driver the registry's `[repos.deploy]` sub-table names; running a
/// stage the driver cannot serve is a loud exit-2 refusal, never a silent
/// in-place surprise.
#[derive(Subcommand)]
enum DeployStage {
    /// docker-ssh driver: resolve a ref to a full sha on the target host
    /// and build `<image_repo>:sha-<short7>` there (host-local image,
    /// never pushed). stdout tail SHA=/SHORT=/IMAGE= is the scheduler
    /// contract.
    Build {
        /// Ref to build (default: the resolved spec's base_branch).
        #[arg(long)]
        r#ref: Option<String>,
        /// Print the resolved spec + the planned stage; ZERO remote calls.
        #[arg(long)]
        dry_run: bool,
    },
    /// docker-ssh driver: deploy a built sha (compose up + one append-only
    /// `.deploy-history` entry). The sha is the build tail's full SHA=.
    Deploy {
        /// Full sha to deploy (from `build`'s SHA= line).
        #[arg(long)]
        sha: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// docker-ssh driver: bounce to the second-to-last `.deploy-history`
    /// entry (no rebuild; appends an action:"rollback" entry).
    Rollback {
        #[arg(long)]
        dry_run: bool,
    },
    /// The post-deploy gate: JSON verdict on stdout, human summary on
    /// stderr; exit 0 PASS / 1 FAIL / 2 config (the verdict's own mapping).
    Verify {
        #[arg(long)]
        dry_run: bool,
    },
    /// self driver: fast-forward the runtime clone to origin/<base_branch>
    /// and arm the detached daemon restart in place (`FACTORY_DEPLOY_FORCE`
    /// bypasses the idempotence guard, env knob read by the crate).
    /// OPS CAVEAT: this stage runs commands locally through the crate's
    /// LocalRunner (`sh -c`), and the arm is `systemd-run --user ...` —
    /// reachable only with a linger-enabled systemd USER bus. The daemon
    /// CONTAINER does not mount that bus, so run this stage on the host as
    /// the `factory` user (provision grants the user bus + linger);
    /// inside the container the arm fails loudly (exit 1), never silently.
    /// Reaching systemd from inside the container instead means pointing
    /// an SshRunner over loopback — not wired today.
    #[command(name = "self")]
    SelfDeploy {
        #[arg(long)]
        dry_run: bool,
    },
}

/// The human verdict a `finding` override records; `false-positive` is the
/// only override that removes a finding from the gate (8A §2).
#[derive(Subcommand)]
enum FindingVerdict {
    /// Reclassify as false positive: stops blocking and leaves the fix
    /// batch; the row stays for reviewer-accuracy scoring.
    FalsePositive,
}

/// The export targets (`factory export <dataset>`).
#[derive(Subcommand)]
enum ExportDataset {
    /// The M5 Laya dataset: one JSONL line per task — the full
    /// machine-readable record the operator-side LLM judge scores
    /// (docs/specs/12A §2).
    Laya {
        /// Output file, truncated; one JSON object per line.
        #[arg(long)]
        out: PathBuf,
    },
}

/// The operator verbs on `factory foreman` (15A §3.4); no subcommand
/// runs the watcher loop itself.
#[derive(Subcommand)]
enum ForemanAction {
    /// Heartbeat age, pause flag, 24h observations, open episodes, and
    /// today's diagnosis budget usage.
    Status,
    /// Suspend autonomous acts immediately (watching continues).
    Pause,
    /// Lift the pause.
    Resume,
}

/// Resolve a path knob: explicit flag, then env var, then each candidate in
/// order if it exists, then the last candidate as the stated default (its
/// later read error names the path instead of a silent substitution).
fn pick(explicit: Option<PathBuf>, env_var: &str, candidates: &[&str]) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    if let Ok(v) = std::env::var(env_var) {
        return v.into();
    }
    for c in candidates {
        let p = PathBuf::from(c);
        if p.exists() {
            return p;
        }
    }
    PathBuf::from(candidates[candidates.len() - 1])
}

fn die(msg: String) -> ! {
    eprintln!("factory: {msg}");
    std::process::exit(2);
}

/// The store knob, then the open: same `pick` ladder as every other path.
fn open_store(db: Option<PathBuf>) -> Store {
    let path = pick(
        db,
        "FACTORY_DB",
        &["/var/lib/factory/factory.sqlite3", "./factory.sqlite3"],
    );
    match Store::open(&path) {
        Ok(s) => s,
        Err(e) => die(format!("cannot open store {}: {e}", path.display())),
    }
}

/// Where the registry lives: the explicit flag, then `$FACTORY_CONFIG`, then
/// the two installed locations (the last doubled as the name to print when no
/// file exists at all). One resolver for every reader, so an advisory print can
/// never name a different file than the command acted against (round-2 review
/// on #18); `read_registry_text` and `load_registry_advisory` both call it.
fn registry_path(config: Option<PathBuf>) -> PathBuf {
    pick(
        config,
        "FACTORY_CONFIG",
        &["/opt/factory/config/repos.toml", "config/repos.toml"],
    )
}

/// Whether a human pointed at a registry explicitly (flag or env). If they
/// did, a file that cannot be read is worth printing even when nothing
/// exists: a typo'd `$FACTORY_CONFIG` must not look like a repo with no
/// threshold to compare against.
fn registry_named_by_operator(config: Option<PathBuf>) -> bool {
    config.is_some() || std::env::var_os("FACTORY_CONFIG").is_some()
}

/// The registry knob ladder (`pick`) file text; every read failure dies.
/// One read feeds both the repos parse and the `[settings]` gate — the
/// self-modification flag must come from the same bytes the repos were
/// judged on, never a re-read that could race a config edit (11A §2).
fn read_registry_text(config: Option<PathBuf>) -> String {
    let config_path = registry_path(config);
    match std::fs::read_to_string(&config_path) {
        Ok(t) => t,
        Err(e) => die(format!(
            "cannot read registry {}: {e}",
            config_path.display()
        )),
    }
}

/// Registry read + parse; every failure dies.
fn load_registry(config: Option<PathBuf>) -> Vec<RepoConfig> {
    let text = read_registry_text(config);
    match parse_registry(&text) {
        Ok(r) => r,
        Err(e) => die(format!("registry parse: {e}")),
    }
}

/// Token file if one exists on the knob ladder, else the env token.
/// Returns the resolved GitHub handle AND the CONTENT it used — the
/// daemon's own credential is a trace-redaction value (11A §6) and must
/// not be re-read from the ladder after the choice was made.
fn resolve_gh(token_file: Option<PathBuf>) -> (GitHub, String) {
    // Optional distinct reviewer identity for PR comments (post_comment).
    // Absent => None => comments fall back to the owner token (additive).
    let comment_token = resolve_comment_token();
    if let Some(tf) = pick_option_exists(
        token_file,
        "FACTORY_TOKEN_FILE",
        &["/run/secrets/github_token"],
    ) {
        let content = match std::fs::read_to_string(&tf) {
            Ok(t) => t.trim().to_string(),
            Err(e) => die(format!("token file {}: {e}", tf.display())),
        };
        (
            GitHub::from_token_with_comment_token(content.clone(), comment_token),
            content,
        )
    } else if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        let content = token.clone();
        (
            GitHub::from_token_with_comment_token(token, comment_token),
            content,
        )
    } else {
        die("no GitHub token: pass --token-file or set GITHUB_TOKEN".into());
    }
}

/// The comment-identity token CONTENT for [`resolve_gh`]: the
/// `FACTORY_REVIEWER_TOKEN_FILE` knob, then `/run/secrets/github_reviewer_token`
/// — the same file-ladder shape as the owner token, minus the env-only fallback.
/// Optional: absent/empty yields `None`, so PR comments fall back to the owner
/// token and the daemon behaves exactly as before until a reviewer token is
/// mounted. Never staged into a task container (11A §2), like the owner cred.
fn resolve_comment_token() -> Option<String> {
    if let Some(tf) = pick_option_exists(
        None,
        "FACTORY_REVIEWER_TOKEN_FILE",
        &["/run/secrets/github_reviewer_token"],
    ) {
        if let Ok(t) = std::fs::read_to_string(&tf) {
            let t = t.trim().to_string();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

/// The runtime model endpoint as a firewall destination: `host[:port]`
/// stripped from the `FACTORY_LLM_API_BASE` URL knob (same rule as
/// `factory-agent`'s pr-agent launcher — the egress firewall speaks bare
/// host literals, 11A §2). Unset or empty knob = `None` = baseline egress
/// only, which fails a model call loudly rather than opening a hole.
fn llm_endpoint() -> Option<String> {
    let base = std::env::var("FACTORY_LLM_API_BASE").ok()?;
    let rest = match base.find("://") {
        Some(i) => &base[i + 3..],
        None => base.as_str(),
    };
    let host = rest.split(['/', '?']).next().unwrap_or("").trim();
    (!host.is_empty()).then(|| host.to_string())
}

/// The trace-redaction inventory for launches from this process (11A §6):
/// each repo-declared secret NAME resolved against the local env — values
/// live only in the daemon env, so an interactive CLI run pairs them
/// empty, which leaves the `NAME=value` scrub armed without blacking out
/// wrong bytes — plus the resolved GitHub token content under its env
/// name. Mirrors the worker-side construction; the per-mint `task_token`
/// pair is appended per launch by `run_role`.
fn secret_inventory(names: &[String], gh_token: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = names
        .iter()
        .map(|name| (name.clone(), std::env::var(name).unwrap_or_default()))
        .collect();
    pairs.push(("GITHUB_TOKEN".to_string(), gh_token.to_string()));
    pairs
}

/// The two ssh knobs every writer of remote history needs.
fn ssh_paths(deploy_key: Option<PathBuf>, known_hosts: Option<PathBuf>) -> (PathBuf, PathBuf) {
    let key_fallback = home_join(".ssh/discordmod_deploy_key");
    let ssh_key = pick(
        deploy_key,
        "FACTORY_DEPLOY_KEY",
        &["/run/secrets/discordmod_deploy_key", &key_fallback],
    );
    let known_hosts = pick(
        known_hosts,
        "FACTORY_KNOWN_HOSTS",
        &["/run/secrets/discordmod_known_hosts", "/dev/null"],
    );
    (ssh_key, known_hosts)
}

// One argument per CLI flag: the flags ARE the interface; bundling would
// duplicate clap's struct by hand.
#[allow(clippy::too_many_arguments)]
fn cmd_run(
    prompt: &str,
    repo: &str,
    config: Option<PathBuf>,
    token_file: Option<PathBuf>,
    deploy_key: Option<PathBuf>,
    known_hosts: Option<PathBuf>,
    prompts_dir: Option<PathBuf>,
    traces_dir: Option<PathBuf>,
    db: Option<PathBuf>,
) -> ! {
    let registry_text = read_registry_text(config);
    let repos = match parse_registry(&registry_text) {
        Ok(r) => r,
        Err(e) => die(format!("registry parse: {e}")),
    };
    let cfg = match find(&repos, repo) {
        Some(c) => c,
        None => die(format!(
            "repo {repo:?} not in registry (have: {:?})",
            repos.iter().map(|r| &r.name).collect::<Vec<_>>()
        )),
    };
    // The self-modification gate (11A §2/§7): a task against the factory's
    // own registry entry is refused here, before any state is written —
    // the same predicate the worker applies before claim/drive. The
    // message is operator-facing and printed verbatim.
    if let Err(reason) = schedulable(&load_settings(&registry_text), cfg) {
        die(reason);
    }
    // YOLO mode (owner directive, [settings] yolo_mode): the interactive
    // planning half skips its approval prompt and records the approval
    // itself (actor "yolo"); the daemon's walk does the same for parked rows.
    let yolo = load_settings(&registry_text).yolo_mode;
    let (gh, gh_credential) = resolve_gh(token_file);
    let (ssh_key, known_hosts) = ssh_paths(deploy_key, known_hosts);
    let prompts_dir = pick(
        prompts_dir,
        "FACTORY_PROMPTS_DIR",
        &["/opt/factory/prompts", "prompts"],
    );
    let traces_dir = pick(
        traces_dir,
        "FACTORY_TRACES_DIR",
        &["/var/lib/factory/traces", "factory-traces"],
    );
    if let Err(e) = std::fs::create_dir_all(&traces_dir) {
        die(format!(
            "cannot create traces dir {}: {e}",
            traces_dir.display()
        ));
    }
    // The flow derives its /agent scratch mount from traces_dir; a relative
    // path would reach docker as a named volume (see spec_violations).
    let traces_dir = match std::path::absolute(&traces_dir) {
        Ok(p) => p,
        Err(e) => die(format!("traces dir {}: {e}", traces_dir.display())),
    };

    let store = open_store(db);
    let task_id = match store.create_task(prompt, repo) {
        Ok(id) => id,
        Err(e) => die(format!("cannot create task: {e}")),
    };
    // 14A v2: an interactive run owns its row while it drives — the
    // daemon's planning arm skips leased rows, so the two halves never
    // plan the same task twice. A crashed run's lease expires (TTL) and
    // the daemon takes over: that is the resumable-planning promise.
    let lease_owner = format!("cli:{}", actor_id());
    match store.claim(task_id, &lease_owner, CLI_LEASE_TTL_SECS) {
        Ok(true) => {}
        Ok(false) => die(format!(
            "task {task_id} is leased by another driver; refusing to double-plan"
        )),
        Err(e) => die(format!("cannot lease task {task_id}: {e}")),
    }
    let lease_stop = Arc::new(AtomicBool::new(false));
    {
        let store = store.clone();
        let stop = Arc::clone(&lease_stop);
        let owner = lease_owner.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let _ = store.heartbeat(task_id, &owner, CLI_LEASE_TTL_SECS);
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
        });
    }
    // 11A §6 launch plumbing for the interactive planning half: the
    // model endpoint as a firewall destination and the trace-redaction
    // inventory (repo secret names against this env + the resolved
    // token). No tokens dir: task containers carry no credential.
    let traces_redactions = secret_inventory(&cfg.secrets, &gh_credential);
    let mut deps = Deps {
        store,
        task_id,
        omp: OmpAdapter::new(DockerSandbox, traces_dir.clone(), traces_redactions),
        gh,
        ssh_key,
        known_hosts,
        prompts_dir,
        traces_dir,
        llm_endpoint: llm_endpoint(),
        gh_credential,
    };
    let outcome = run_task(cfg, prompt, yolo, &mut deps, &mut io::stdout());
    // Release the interactive lease whatever the outcome (14A v2).
    lease_stop.store(true, Ordering::Relaxed);
    let _ = deps.store.release(task_id, &lease_owner);
    match outcome {
        Ok(outcome) => {
            // M2 handoff: the planning half ends here; the daemon leases the
            // task and drives implementation from the stored events.
            if outcome.state == TaskState::Approved {
                println!("task {task_id} approved — daemon will implement");
                std::process::exit(0);
            }
            println!("task {task_id} finished in state {:?}", outcome.state);
            println!("plan hash: {}", outcome.plan_hash);
            std::process::exit(2);
        }
        Err(e) => die(format!("flow aborted: {e}")),
    }
}

/// The M6 P2 sensor at the actuator (cybernetic A2): the repo's drift rate,
/// rendered when it is at or above that repo's `drift_warn_threshold`. The
/// status aggregate reports drift after the fact; this is the same number at
/// the one moment a human can still act on it — before the implementer runs,
/// with the declared scope in front of them. S3* informational: it never
/// refuses an approve (a drifted task re-parks itself anyway, 8A §7), it makes
/// the next scope tighter. Silence is a case, not a fallback: a repo with no
/// tasks has no denominator, and a repo missing from the registry has no knob
/// to name — neither gets a line.
fn drift_warning(store: &Store, repos: &[RepoConfig], task: u64) -> Option<String> {
    let row = store.all_tasks().ok()?.into_iter().find(|r| r.id == task)?;
    let cfg = find(repos, &row.repo)?;
    let (drifted, total) = store
        .drift_stats()
        .ok()?
        .into_iter()
        .find(|(repo, _, _)| *repo == row.repo)
        .map(|(_, drifted, total)| (drifted, total))?;
    let (rate, threshold) = cfg.drift_warns(drifted, total)?;
    Some(format!(
        "task {task}: DRIFT-WARN {} drifts {drifted}/{total} tasks (rate {rate:.2}, threshold {threshold:.2} {}) — name the exact files this plan may touch: every drifted task spends a full planner+implementer+review round being re-approved",
        row.repo,
        cfg.drift_warn_threshold_source()
    ))
}

/// The registry read for an advisory print: same path resolution as the
/// command that acts (`registry_path`, shared with `read_registry_text` so the
/// annotation can never name a different file than the approve read), but no
/// failure here ends the process, and no failure goes unsaid when the human
/// could act on it (round-2 review on #18). `cmd_approve`'s verdict is the
/// store write it already made plus its exit code: dying after the approval
/// line reported a failed approve for a plan that genuinely approved, and
/// printing nothing made a broken registry look exactly like a healthy board.
enum RegistryAdvice {
    /// Read and parsed: the sensor may print a rate.
    Read(Vec<RepoConfig>),
    /// A registry was found, or the operator named one, and it could not be
    /// used — which is blindness, not health, and gets its own line. `reason`
    /// separates the two fixable shapes: bytes that will not parse, and a file
    /// that could not be read at all.
    Unusable { path: PathBuf, reason: &'static str },
    /// Nothing exists and nobody named a registry: no number to show, and
    /// nobody who could act on hearing that.
    Absent,
}

impl RegistryAdvice {
    /// The line blindness prints, or `None` when there is nothing to say. Kept
    /// as a method so the notice and the variant that warrants it cannot drift
    /// apart in the caller.
    fn notice(&self) -> Option<String> {
        match self {
            RegistryAdvice::Unusable { path, reason } => Some(format!(
                "drift-warn: no rate — registry {reason} at {}",
                path.display()
            )),
            RegistryAdvice::Read(_) | RegistryAdvice::Absent => None,
        }
    }
}

fn load_registry_advisory(config: Option<PathBuf>) -> RegistryAdvice {
    let named = registry_named_by_operator(config.clone());
    let path = registry_path(config);
    match std::fs::read_to_string(&path) {
        Ok(text) => match parse_registry(&text) {
            Ok(repos) => RegistryAdvice::Read(repos),
            Err(_) => RegistryAdvice::Unusable {
                path,
                reason: "unparseable",
            },
        },
        // A path the operator named that is not there is a typo worth printing;
        // a default path that is not there is a machine with no registry
        // installed, which is the absence the command already tolerates.
        Err(_) if named || path.exists() => RegistryAdvice::Unusable {
            path,
            reason: "unreadable",
        },
        Err(_) => RegistryAdvice::Absent,
    }
}

fn cmd_approve(db: Option<PathBuf>, task: u64, out: &mut impl Write) {
    let store = open_store(db);
    // Audit actor: kernel loginuid where available, sanitized $USER
    // otherwise (factory_store::actor_id — every human-action site).
    let actor = actor_id();
    let approved = match store.approve_plan(task, &actor) {
        Ok(a) => a,
        Err(e) => die(format!("task {task}: {e}")),
    };
    if approved {
        let hash = match store.latest_plan_version(task) {
            Ok(Some(p)) => p.hash,
            Ok(None) => die(format!("task {task}: approved but no plan version stored")),
            Err(e) => die(format!("task {task}: {e}")),
        };
        let _ = writeln!(out, "task {task}: plan approved — bound to hash {hash}");
    } else {
        let _ = writeln!(out, "task {task}: nothing pending");
    }
    // The warning rides the approve voice unconditionally — printed whether
    // this approve bound a plan or found nothing pending, because the number
    // describes the repo, not this invocation. The registry read never dies:
    // the approval is already committed here, so a registry nobody can use
    // removes the rate line and prints that it could not read one, leaving the
    // exit code — the verdict a wrapping script reads — alone.
    match load_registry_advisory(None) {
        RegistryAdvice::Read(repos) => {
            if let Some(line) = drift_warning(&store, &repos, task) {
                let _ = writeln!(out, "{line}");
            }
        }
        // Blindness gets its own line: silence from the sensor is exactly what
        // a healthy repo prints, and a reader cannot tell the two apart.
        advice => {
            if let Some(notice) = advice.notice() {
                let _ = writeln!(out, "{notice}");
            }
        }
    }
}

fn cmd_answer(db: Option<PathBuf>, task: u64, text: Option<String>) {
    let store = open_store(db);
    // Persist the text when given (14A §4): the re-driven planner seeds
    // its transcript from `task_answers`, so a text answer dropped here
    // would make it re-ask.
    if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
        if let Err(e) = store.record_task_answer(task, "", &text, &actor_id()) {
            die(format!("task {task}: {e}"));
        }
    }
    let dedup = format!("answer:{task}:{}", Utc::now().to_rfc3339());
    match store.record(task, &TaskEvent::Answered { actor: actor_id() }, &dedup) {
        Ok(true) => println!("answer recorded for task {task}"),
        Ok(false) => println!("answer already recorded for task {task}"),
        Err(e) => die(format!("task {task}: {e}")),
    }
    println!(
        "note: plan questions are answered interactively inside `factory run`; \
         this records the answer for daemon-mode tasks."
    );
}

fn cmd_escalate(db: Option<PathBuf>, task: u64, abandon: bool) {
    let store = open_store(db);
    let event = if abandon {
        TaskEvent::EscalationAbandon
    } else {
        TaskEvent::EscalationResume
    };
    let dedup = format!("escalate:{task}:{}", Utc::now().to_rfc3339());
    match store.record(task, &event, &dedup) {
        Ok(true) => println!(
            "task {task}: escalation {} — daemon resumes from {}",
            if abandon { "abandoned" } else { "resumed" },
            if abandon {
                "Rejected (terminal)"
            } else {
                "the state it parked in"
            }
        ),
        Ok(false) => println!("task {task}: this escalation decision is already recorded"),
        Err(e) => die(format!("task {task}: {e}")),
    }
}

fn cmd_ack(db: Option<PathBuf>, task: u64) {
    let store = open_store(db);
    let acked = match store.ack_security_escalations(task, &actor_id()) {
        Ok(n) => n,
        Err(e) => die(format!("task {task}: {e}")),
    };
    println!("task {task}: acked {acked} security escalation(s)");
    if acked == 0 {
        return;
    }
    // The ack unblocks the park only where a park happened: resume an
    // Escalated task from the state it parked in (contract §8).
    let state = match store.project(task) {
        Ok(t) => t.state,
        Err(e) => die(format!("task {task}: {e}")),
    };
    if state != TaskState::Escalated {
        return;
    }
    let resumes = match store.replay(task) {
        Ok(log) => log
            .iter()
            .filter(|r| matches!(r.event, TaskEvent::EscalationResume))
            .count(),
        Err(e) => die(format!("task {task}: {e}")),
    };
    let dedup = format!("m3:resume:{task}:{}", resumes + 1);
    match store.record(task, &TaskEvent::EscalationResume, &dedup) {
        Ok(true) => {
            println!("task {task}: escalation resumed — daemon resumes from the state it parked in")
        }
        Ok(false) => println!("task {task}: this resume is already recorded ({dedup})"),
        // A rejected transition is the projection disagreeing with us, not a
        // CLI fault — print the anomaly, the ack already committed.
        Err(StoreError::Transition(e)) => {
            println!("task {task}: ANOMALY(resume rejected: {e})")
        }
        Err(e) => die(format!("task {task}: {e}")),
    }
}

fn merge_confirm_gates(store: &Store, task: u64) -> Result<(u64, String), String> {
    let projection = store
        .project(task)
        .map_err(|e| format!("task {task}: {e}"))?;
    if projection.state.is_terminal() {
        return Err(format!(
            "task {task}: merge confirmation refused — row is terminal ({:?})",
            projection.state
        ));
    }
    let Some((pr_number, head)) = store
        .latest_head(task)
        .map_err(|e| format!("task {task}: {e}"))?
    else {
        return Err(format!(
            "task {task}: no recorded PR head — nothing to reconcile"
        ));
    };
    Ok((pr_number, head))
}

fn cmd_merge_confirm(db: Option<PathBuf>, task: u64) {
    let store = open_store(db);
    let (pr_number, head) = match merge_confirm_gates(&store, task) {
        Ok(facts) => facts,
        Err(e) => die(e),
    };
    let dedup = format!("merge_confirm:{task}:{}", Utc::now().to_rfc3339());
    match store.record(
        task,
        &TaskEvent::PrMergedConfirmed { actor: cli_actor() },
        &dedup,
    ) {
        Ok(true) => println!(
            "task {task}: merge confirmed for PR #{pr_number} at {head} — daemon verifies the recorded head on the next observe and closes the row"
        ),
        Ok(false) => println!("task {task}: this merge confirmation is already recorded"),
        Err(StoreError::Transition(e)) => {
            die(format!("task {task}: ANOMALY(merge confirm rejected: {e})"))
        }
        Err(e) => die(format!("task {task}: {e}")),
    }
}

fn cmd_open_pr(db: Option<PathBuf>, task: u64) {
    let store = open_store(db);
    let dedup = format!("open_pr:{task}:{}", Utc::now().to_rfc3339());
    match store.record(
        task,
        &TaskEvent::PrOpenConfirmed { actor: cli_actor() },
        &dedup,
    ) {
        Ok(true) => {
            // The state after the transition: the confirm returns the row
            // to the state the escalation froze — the daemon's confirm
            // path drives it from there.
            let state = match store.project(task) {
                Ok(t) => t.state,
                Err(e) => die(format!("task {task}: {e}")),
            };
            println!(
                "task {task}: PR open confirmed — daemon pushes the committed work and opens the PR (row now {state:?})"
            );
        }
        Ok(false) => println!("task {task}: this PR confirmation is already recorded"),
        // A rejected transition is the projection refusing a confirm on a
        // row that is not `Escalated` (or a terminal row): the anomaly
        // shape, nothing written (cmd_ack's Invalid discipline).
        Err(StoreError::Transition(e)) => die(format!(
            "task {task}: ANOMALY(pr-open confirm rejected: {e})"
        )),
        Err(e) => die(format!("task {task}: {e}")),
    }
}

fn cmd_finding(db: Option<PathBuf>, id: i64) {
    let store = open_store(db);
    let done = match store.reclassify_finding(id, FindingClass::FalsePositive, &actor_id()) {
        Ok(d) => d,
        Err(e) => die(format!("finding {id}: {e}")),
    };
    if done {
        println!("finding {id}: reclassified as false positive — gate inputs updated");
    } else {
        println!("no such finding: {id}");
    }
}

/// Strip terminal control characters (C0/C1) from agent-supplied text
/// before it reaches the operator's terminal (2026-12-11 audit):
/// escalation summaries and finding text are model output, and raw
/// ESC/OSC sequences in them would otherwise act on the terminal
/// (title sets, OSC 52 clipboard writes, hyperlink spoofing) when
/// `factory status` prints them. Newlines and tabs survive.
fn stripped(s: &str) -> String {
    s.chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect()
}

/// `factory tui`: the live read-only board over the shared store
/// (docs/factory-tui.md). Same open path as every other command (WAL +
/// busy_timeout); the crate itself only ever reads.
fn cmd_tui(db: Option<PathBuf>) {
    let store = open_store(db);
    if let Err(e) = factory_tui::run(store) {
        die(format!("tui: {e}"));
    }
}

// ------------------------------------------------- agent readiness ----

/// Where the repo facts live (docs/, images/, eval/) — the fact root.
/// (1) the `is_factory: true` entry's checkout when it is an existing
/// directory AND the operator did NOT name a registry explicitly: this
/// is the daemon-container case, where the registry is baked at
/// /opt/factory/config/repos.toml but the repo itself (docs/, images/,
/// eval/) is the ${HOME}/factory bind mount. An explicit `--config` (or
/// $FACTORY_CONFIG) names the clone to score — a host clone, the eval
/// gate's REPO_ROOT mount — so there the registry's own grandparent is
/// the root, never a second checkout the operator did not point at.
/// (2) the registry file's grandparent when it is an existing directory
/// (`config/repos.toml` sits one level under the root); (3) else
/// unresolved — the caller prints a note, never guesses.
fn fact_root(repos: &[RepoConfig], config: Option<&Path>) -> Option<PathBuf> {
    let named = registry_named_by_operator(config.map(Path::to_path_buf));
    if !named {
        if let Some(factory) = repos.iter().find(|r| r.is_factory) {
            if factory.checkout.is_dir() {
                return Some(factory.checkout.clone());
            }
        }
    }
    // The registry path may be relative (the `config/repos.toml` default);
    // a grandparent of a relative path is meaningless unless resolved.
    let config_path = registry_path(config.map(Path::to_path_buf));
    let config_path = std::fs::canonicalize(&config_path).unwrap_or(config_path);
    let root = config_path.parent()?.parent()?;
    root.is_dir().then(|| root.to_path_buf())
}

/// The IO-sourced facts of one repo at the fact root: the onboarding doc
/// (`docs/onboarding/<name>.md`) and the runner Dockerfile
/// (`images/<rest>/Dockerfile` for the declared runner image). An
/// unmapped runner image name has no Dockerfile to find: the axis is
/// false, never a panic.
fn readiness_facts(root: &Path, cfg: &RepoConfig) -> ReadinessFacts {
    let onboarding = root
        .join("docs")
        .join("onboarding")
        .join(format!("{}.md", cfg.name));
    let dockerfile = factory_core::agent_readiness::runner_dockerfile_rel(&cfg.runner_image)
        .map(|rel| root.join(rel));
    ReadinessFacts {
        runner_dockerfile: dockerfile.is_some_and(|p| p.is_file()),
        onboarding_doc: onboarding.is_file(),
    }
}

/// The committed pinned baseline: `eval/readiness.json` under the fact
/// root. A FILE and not the store: the eval one-shot container mounts
/// only the repo + docker socket (compose.yaml), never the factory-home
/// DB volume — a DB-stored score is invisible to the gate it must feed.
/// Versioned in git: the baseline's history IS the trend for this slice.
/// Pinning is a deliberate human act (`factory readiness`, then commit);
/// the daemon/CLI never auto-writes it on ticks.
fn readiness_baseline_path(root: &Path) -> PathBuf {
    root.join("eval").join("readiness.json")
}

/// One pinned repo: points + the four axes at pin time.
struct PinnedRepo {
    points: u8,
    axes: ReadinessAxes,
}

/// Read + validate the pinned baseline. Err is operator-facing (the
/// `--check` line or the pin-mode diff note); an unparseable baseline
/// reads as "no usable baseline", never as a silent pass. The axis keys
/// are REQUIRED: a future axis addition makes every older baseline
/// refuse to load — the deliberate re-pin the plan names, never a silent
/// rescale.
fn read_baseline(root: &Path) -> Result<BTreeMap<String, PinnedRepo>, String> {
    let path = readiness_baseline_path(root);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("unparseable JSON: {e}"))?;
    let repos = value
        .get("repos")
        .and_then(|v| v.as_object())
        .ok_or("baseline has no `repos` object")?;
    let mut out = BTreeMap::new();
    for (name, entry) in repos {
        let points = entry
            .get("points")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| format!("repo {name}: no `points`"))?;
        let points = u8::try_from(points)
            .map_err(|_| format!("repo {name}: points {points} outside 0..=255"))?;
        let axes_obj = entry
            .get("axes")
            .and_then(|v| v.as_object())
            .ok_or_else(|| format!("repo {name}: no `axes` object"))?;
        let mut axes = ReadinessAxes {
            checks: false,
            required_checks: false,
            runner: false,
            docs: false,
        };
        for (key, slot) in [
            ("checks", &mut axes.checks),
            ("required_checks", &mut axes.required_checks),
            ("runner", &mut axes.runner),
            ("docs", &mut axes.docs),
        ] {
            *slot = axes_obj
                .get(key)
                .and_then(|v| v.as_bool())
                .ok_or_else(|| format!("repo {name}: axes.{key} missing or not a bool"))?;
        }
        out.insert(name.clone(), PinnedRepo { points, axes });
    }
    Ok(out)
}

/// Assemble + write the pinned baseline: `pinned_at` (UTC, now) + one
/// entry per scored repo, sorted keys so two runs over the same facts
/// produce byte-identical files — a diff in git history is a real change,
/// never formatting. Returns the written path.
fn write_baseline(root: &Path, scores: &[(String, AgentReadiness)]) -> Result<PathBuf, String> {
    let mut sorted: Vec<&(String, AgentReadiness)> = scores.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut repos = serde_json::Map::new();
    for (name, s) in sorted {
        repos.insert(
            name.clone(),
            serde_json::json!({
                "points": s.points,
                "axes": {
                    "checks": s.axes.checks,
                    "required_checks": s.axes.required_checks,
                    "runner": s.axes.runner,
                    "docs": s.axes.docs,
                },
            }),
        );
    }
    let doc = serde_json::json!({
        "pinned_at": Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "repos": repos,
    });
    let path = readiness_baseline_path(root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    text.push('\n');
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// `factory readiness` (gap P2.8): the 4-axis score for every registered
/// repo from the registry + the repo facts at the fact root, then either
/// pin (default — print the table, diff the existing baseline, write
/// eval/readiness.json) or gate (`--check` — read-only, exit 1 on
/// degradation). No store involvement. Returns the process exit code:
/// 0 ok / 1 check failure / 2 the die ladder (config).
fn cmd_readiness(check: bool, config: Option<PathBuf>, out: &mut impl Write) -> i32 {
    let repos = load_registry(config.clone());
    let root = match fact_root(&repos, config.as_deref()) {
        Some(r) => r,
        None => die(format!(
            "cannot resolve the fact root: no is_factory checkout directory exists, and the registry's grandparent ({}) is not one — run from a repo clone or mount the checkout",
            registry_path(config).display()
        )),
    };
    let scores: Vec<(String, AgentReadiness)> = repos
        .iter()
        .map(|cfg| {
            let facts = readiness_facts(&root, cfg);
            (
                cfg.name.clone(),
                factory_core::agent_readiness::score(cfg, &facts),
            )
        })
        .collect();
    if check {
        return readiness_check(&root, &scores, out);
    }
    // Pin mode: table, diff vs the existing baseline, write.
    let _ = writeln!(
        out,
        "agent readiness — 4 axes from the registry + repo facts (fact root: {})",
        root.display()
    );
    let _ = writeln!(
        out,
        "{:<16} {:<7} {:<8} {:<17} {:<8} {:<6}",
        "repo", "points", "checks", "required_checks", "runner", "docs"
    );
    for (name, s) in &scores {
        let mark = |b: bool| if b { "x" } else { "-" };
        let _ = writeln!(
            out,
            "{:<16} {:<7} {:<8} {:<17} {:<8} {:<6}",
            name,
            format!("{}/4", s.points),
            mark(s.axes.checks),
            mark(s.axes.required_checks),
            mark(s.axes.runner),
            mark(s.axes.docs),
        );
    }
    match read_baseline(&root) {
        Ok(baseline) => {
            for (name, s) in &scores {
                match baseline.get(name) {
                    None => {
                        let _ = writeln!(
                            out,
                            "diff vs baseline: {name} — UNPINNED (new in the registry)"
                        );
                    }
                    Some(pinned) => {
                        let gained = s.axes.lost_vs(&pinned.axes);
                        let lost = pinned.axes.lost_vs(&s.axes);
                        let detail = if gained.is_empty() && lost.is_empty() {
                            " (unchanged)".to_string()
                        } else {
                            let mut parts = Vec::new();
                            if !gained.is_empty() {
                                parts.push(format!("gained: {}", gained.join(", ")));
                            }
                            if !lost.is_empty() {
                                parts.push(format!("lost: {}", lost.join(", ")));
                            }
                            format!(" ({})", parts.join("; "))
                        };
                        let _ = writeln!(
                            out,
                            "diff vs baseline: {name} {}/4 vs pinned {}/4{}",
                            s.points, pinned.points, detail
                        );
                    }
                }
            }
        }
        Err(e) => {
            let _ = writeln!(out, "diff vs baseline: none usable ({e}) — pinning fresh");
        }
    }
    match write_baseline(&root, &scores) {
        Ok(path) => {
            let _ = writeln!(out, "wrote {} — commit it to pin", path.display());
            0
        }
        Err(e) => die(format!("cannot write baseline: {e}")),
    }
}

/// The `--check` gate: every registered repo at or above its pinned
/// points, every baseline entry still in the registry. Failures print
/// operator-facing lines and return 1; an improvement prints an
/// informational IMPROVED line and does NOT fail (the gate catches
/// degradation, per P2.8 — a registry change demands a re-pin, loud
/// beats silent). The baseline itself missing or unparseable fails with
/// the pin hint: a gate with nothing pinned never passes.
fn readiness_check(root: &Path, scores: &[(String, AgentReadiness)], out: &mut impl Write) -> i32 {
    let baseline = match read_baseline(root) {
        Ok(b) => b,
        Err(e) => {
            let _ = writeln!(
                out,
                "readiness --check: no usable pinned baseline ({e}) — run `factory readiness` to pin"
            );
            return 1;
        }
    };
    let mut failures = 0;
    for (name, s) in scores {
        match baseline.get(name) {
            None => {
                failures += 1;
                let _ = writeln!(
                    out,
                    "UNPINNED {name} — not in the pinned baseline; run `factory readiness` to pin"
                );
            }
            Some(pinned) => {
                if s.points < pinned.points {
                    failures += 1;
                    let lost = pinned.axes.lost_vs(&s.axes);
                    let lost_text = if lost.is_empty() {
                        String::new()
                    } else {
                        format!(" — axes lost: {}", lost.join(", "))
                    };
                    let _ = writeln!(
                        out,
                        "DEGRADED {name} {}/4 < pinned {}/4{lost_text}",
                        s.points, pinned.points
                    );
                } else if s.points > pinned.points {
                    let gained = s.axes.lost_vs(&pinned.axes);
                    let gained_text = if gained.is_empty() {
                        String::new()
                    } else {
                        format!(" — axes gained: {}", gained.join(", "))
                    };
                    let _ = writeln!(
                        out,
                        "IMPROVED {name} {}/4 > pinned {}/4{gained_text} — re-pin: `factory readiness`",
                        s.points, pinned.points
                    );
                }
            }
        }
    }
    for stale in baseline
        .keys()
        .filter(|n| !scores.iter().any(|(name, _)| name == *n))
    {
        failures += 1;
        let _ = writeln!(
            out,
            "STALE {stale} — in the pinned baseline, gone from the registry; re-pin after the registry change"
        );
    }
    if failures > 0 {
        let _ = writeln!(out, "readiness --check: {failures} failure(s)");
        return 1;
    }
    let _ = writeln!(
        out,
        "readiness: {} repo(s) at or above the pinned baseline",
        scores.len()
    );
    0
}

fn cmd_status(db: Option<PathBuf>, out: &mut impl Write) {
    cmd_status_at(db, Utc::now(), out);
}

/// `cmd_status` with the clock passed in: the weekly-merge window is the one
/// line whose reading depends on "now", so the test pins the clock instead of
/// back-dating a merge event behind the store's back.
fn cmd_status_at(db: Option<PathBuf>, now: chrono::DateTime<Utc>, out: &mut impl Write) {
    let store = open_store(db);
    let rows = match store.all_tasks() {
        Ok(r) => r,
        Err(e) => die(format!("cannot read tasks: {e}")),
    };
    if rows.is_empty() {
        let _ = writeln!(out, "no tasks");
        return;
    }
    // The gate block needs each repo's required checks + reviewer roster;
    // loaded once, and an unregistered repo just skips those lines.
    let repos = load_registry(None);
    // YOLO mode is an operator-visible daemon-wide gate (owner directive):
    // say so when raised; silence is the default.
    if load_settings(&read_registry_text(None)).yolo_mode {
        let _ = writeln!(
            out,
            "[settings] yolo_mode = true — plans auto-approved by the daemon (actor \"yolo\"); security acks and human merge unchanged"
        );
    }
    // The effective-spec preview (11A §8) reads the same launch knobs the
    // flow gets: only the model endpoint. Task containers carry no
    // credential, so the preview needs no credential presence at all.
    let llm = llm_endpoint();
    let _ = writeln!(
        out,
        "{:<4} {:<20} {:<20} {:<5} {:<24} {:<25} pr",
        "id", "repo", "state", "tier", "lease", "expires"
    );
    for row in &rows {
        let anomaly = match store.verify_projection(row.id) {
            Ok(true) => "",
            Ok(false) => "  ANOMALY(stored != replay)",
            Err(e) => die(format!("task {}: {e}", row.id)),
        };
        // TaskState is a unit-variant enum with no Display; Debug is the
        // one-word name, which is what the table wants.
        let _ = writeln!(
            out,
            "{:<4} {:<20} {:<20?} {:<5} {:<24} {:<25} {:<50}{}",
            row.id,
            row.repo,
            row.state,
            row.tier.as_deref().unwrap_or("-"),
            row.lease_owner.as_deref().unwrap_or("-"),
            row.lease_expires_at.as_deref().unwrap_or("-"),
            row.pr_url.as_deref().unwrap_or("-"),
            anomaly,
        );
        let escalation = match store.latest_escalation(row.id) {
            Ok(e) => e,
            Err(e) => die(format!("task {}: {e}", row.id)),
        };
        if let Some(summary) = escalation {
            for line in summary.lines() {
                let _ = writeln!(out, "    | {}", stripped(line));
            }
        }
        let head = match store.latest_head(row.id) {
            Ok(h) => h,
            Err(e) => die(format!("task {}: {e}", row.id)),
        };
        if let Some((_pr, sha)) = head {
            print_gate(&store, &repos, row, &sha, out);
        }
        // The effective launch shape for this state (11A §8): one compact
        // JSON line, the same `TaskSpec` the launch gate judges. A repo
        // absent from the registry has no knowable launch shape, so the
        // line skips — same rule as the gate block. Terminal and
        // takeover states dispatch no agents and print none (12A §9).
        if let Some(cfg) = find(&repos, &row.repo) {
            if let Some(spec) = effective_spec(cfg, llm.as_deref(), row.id, row.state) {
                let json = match serde_json::to_string(&spec) {
                    Ok(j) => j,
                    Err(e) => die(format!("task {}: cannot serialize spec: {e}", row.id)),
                };
                let _ = writeln!(out, "    spec: {json}");
            }
        }
    }
    // The four aggregate blocks — M5 P2 outcome, M6 weekly merge, A2 drift,
    // A8 overhead — come from the shared StatusAggregate: the same source
    // the web dashboard serves (AC: "same numbers as factory status"), so
    // the lines below and the UI can never drift apart. The resolution rules
    // (watched-days consensus, knob-consensus overhead threshold, the
    // 3*7/7 target) live in factory_store::metrics, verbatim.
    let agg = match factory_store::metrics::StatusAggregate::compute(&store, &rows, &repos, now) {
        Ok(a) => a,
        Err(e) => die(format!("cannot read status aggregate: {e}")),
    };
    // The M5 P2 outcome aggregate, one line under the task table: how many
    // merged tasks the outcome observer marked regressed. The watch window
    // is the registry's `outcome_watch_days` when every repo agrees (via
    // the core getter, so absence reports the default); one global line
    // cannot carry per-repo windows, so a disagreeing or absent registry
    // shows the shipped default constant. Round-1 finding 14: the line
    // names its actuator — every regression wrote an `outcome_regression`
    // escalation packet on its task row, readable with
    // `factory status <task>`; the row itself stays `Merged` (the event
    // is a no-op self-loop), so the packet is the handle a human pulls.
    // Gap 4: each observed regression also auto-creates ONE prioritized
    // follow-up task per source (priority 1, origin-guarded — the loop
    // guard); the follow-up is a plain `Received` task behind the human
    // plan-approval gate. Gap 11 adds the manual handle: `factory
    // followups` / `factory followup <task>` commit the drafted
    // follow-up task and append `FollowUpProposed` to the regressed row.
    let (merged, regressed) = match store.outcome_stats() {
        Ok(s) => s,
        Err(e) => die(format!("cannot read outcome stats: {e}")),
    };
    let watched_days = {
        let windows: Vec<u32> = repos.iter().map(|c| c.outcome_watch_days()).collect();
        match windows.first().copied() {
            Some(d) if windows.iter().all(|w| *w == d) => d,
            _ => DEFAULT_OUTCOME_WATCH_DAYS,
        }
    };
    let _ = writeln!(
        out,
        "outcome: {regressed}/{merged} merged tasks regressed (watched {watched_days}d; each regression auto-creates one prioritized follow-up task per source and carries an outcome_regression packet — the labels ride `factory export laya`; a Merged row is terminal and no verb reopens it; the manual proposal handle stays `factory followups` / `factory followup <task>`)"
    );
    // M6 exit instrument: the weekly merge rate, the number the milestone is
    // judged on — read from `Merged` event timestamps (`merged_counts_since`),
    // the same timestamped fact the outcome watcher already walks. Printed
    // even at zero: a target with no line printed is a target nobody checked.
    let merged_window_days = agg.merged.window_days;
    let merged_total = agg.merged.total;
    let per_repo = if agg.merged.per_repo.is_empty() {
        "no merges in the window".to_string()
    } else {
        agg.merged
            .per_repo
            .iter()
            .map(|(repo, n)| format!("{repo} {n}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    // The label and the target sentence read the constant, both halves of it
    // (round-2 nit on #16): widening `merged_window_days` used to leave the
    // line claiming a week it had not measured, and the target still said
    // "/week" beside an N-day count. 7 days scales the published target exactly,
    // so the shipped wording is unchanged and no future window can lie.
    let target_in_window = agg.merged.target_in_window;
    let _ = writeln!(
        out,
        "merged {merged_window_days}d: {merged_total} ({per_repo}) — the M6 throughput target is ≥ {target_in_window} per {merged_window_days} days from `Merged` event timestamps"
    );
    // A2: per-repo scope-drift rate, one line per repo with tasks (the
    // planner-quality lever — each drifted task is a re-plan cycle the
    // scope gate at `approve` could have tightened away; `approve` is the
    // actuator named on the line).
    for (repo, drifted, total) in &agg.drift {
        if *total == 0 {
            continue;
        }
        let _ = writeln!(
            out,
            "drift: {drifted}/{total} tasks in {repo} drifted (planner lever: approve tightens scope)"
        );
    }
    // A8: per-tier verification-overhead ratio (review + planner + pr-agent
    // tokens vs implementation tokens). A tier with no implementation
    // tokens renders nothing — the ratio is undefined there, no overspend
    // evidence yet. The threshold is the registry's
    // `verification_overhead_ratio_max` knob (the actuator named on the
    // line): one distinct knob value among the repos hosting this tier's
    // tasks is that tier's threshold; absent or disagreeing knobs, the
    // shipped default constant — one global line cannot carry conflicting
    // knobs (same rule as `watched_days` above). The consensus resolution
    // and the OVERHEAD-ALERT flag live in the aggregate.
    for row in &agg.overhead {
        if row.implementation == 0 {
            continue;
        }
        let alert = if row.alert { "OVERHEAD-ALERT " } else { "" };
        let _ = writeln!(
            out,
            "{alert}overhead: tier {tier} {verification}/{implementation} tokens (ratio {ratio:.1}, threshold {max} in config/repos.toml)",
            tier = row.tier,
            verification = row.verification,
            implementation = row.implementation,
            ratio = row.ratio,
            max = row.threshold,
        );
    }
    // P2.8: the agent-readiness lines, one per registered repo — the
    // same signal `factory readiness --check` gates the eval env scan
    // on, at the operator's board. Display-only: a missing or
    // unparseable baseline prints the pin hint, never fails status (the
    // gate is eval's job). Follows the aggregate blocks' rule: the
    // empty-store early return above means this prints only with tasks
    // on the board.
    match fact_root(&repos, None) {
        None => {
            let _ = writeln!(
                out,
                "readiness: fact root unresolved (no is_factory checkout dir; the registry's grandparent is not one) — `factory readiness` to pin"
            );
        }
        Some(root) => {
            let baseline = read_baseline(&root).unwrap_or_default();
            for cfg in &repos {
                let facts = readiness_facts(&root, cfg);
                let s = factory_core::agent_readiness::score(cfg, &facts);
                match baseline.get(&cfg.name) {
                    None => {
                        let _ = writeln!(
                            out,
                            "readiness: {} {}/4 (no pinned baseline — factory readiness)",
                            cfg.name, s.points
                        );
                    }
                    Some(pinned) => {
                        let flag = if s.points < pinned.points {
                            let lost = pinned.axes.lost_vs(&s.axes);
                            if lost.is_empty() {
                                " DEGRADED".to_string()
                            } else {
                                format!(" DEGRADED — missing: {}", lost.join(", "))
                            }
                        } else {
                            String::new()
                        };
                        let _ = writeln!(
                            out,
                            "readiness: {} {}/4 (pinned {}/4){flag}",
                            cfg.name, s.points, pinned.points
                        );
                    }
                }
            }
        }
    }
}

/// The M3 gate block for a task that has a PR head: CI rollup, reviewer
/// approvals, blocking findings, security acks, and the one-line verdict
/// from the same predicate the orchestrator gates on (8A §3).
fn print_gate(store: &Store, repos: &[RepoConfig], row: &TaskRow, sha: &str, out: &mut impl Write) {
    let _ = writeln!(out, "    head {}", &sha[..sha.len().min(12)]);
    let cfg = find(repos, &row.repo);
    // Repo not in the registry: the required-check/reviewer sets are unknow-
    // able, so the gate lines (and the verdict that consumes them) skip.
    let rollup = cfg.map(|c| match store.ci_rollup(row.id, sha, &c.required_checks) {
        Ok(r) => r,
        Err(e) => die(format!("task {}: {e}", row.id)),
    });
    if let Some(r) = &rollup {
        if r.failed.is_empty() && !r.pending && r.missing.is_empty() {
            let _ = writeln!(out, "    ci: green");
        } else if !r.failed.is_empty() {
            let names = r
                .failed
                .iter()
                .map(|f| stripped(&f.name))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(out, "    ci: red({} failed): {names}", r.failed.len());
        } else {
            let _ = writeln!(out, "    ci: pending");
        }
    }
    // Tier 1 runs only the first required role (8A §6); the stored tier is
    // the serde name of RiskTier.
    let tier1 = row
        .tier
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("tier1"));
    let mut reviewers_ok = false;
    if let Some(c) = cfg {
        let roles: &[String] = match (tier1, c.reviewers.split_first()) {
            (true, Some((first, _))) => std::slice::from_ref(first),
            (true, None) => &[],
            (false, _) => &c.reviewers,
        };
        // One store query, the same predicate the daemon gates on: "every
        // tier-required reviewer's latest verdict on THIS head is an approve"
        // (8A §3 — a missing verdict is not an approval; empty roster is
        // vacuously approved). A hand-rolled `&=` fold here once mis-aggregated
        // an approved Tier1 head as not-ready, so the CLI must defer to the
        // single tested implementation rather than recompute it.
        reviewers_ok = match store.reviewers_approved(row.id, sha, roles) {
            Ok(a) => a,
            Err(e) => die(format!("task {}: {e}", row.id)),
        };
        let mut parts = Vec::new();
        for role in roles {
            let ok = match store.reviewers_approved(row.id, sha, std::slice::from_ref(role)) {
                Ok(a) => a,
                Err(e) => die(format!("task {}: {e}", row.id)),
            };
            parts.push(format!("{role}={}", if ok { "yes" } else { "pending" }));
        }
        if !parts.is_empty() {
            let _ = writeln!(out, "    review: {}", parts.join(" "));
        }
    }
    let blocking = match store.open_blocking_count(row.id, sha) {
        Ok(n) => n,
        Err(e) => die(format!("task {}: {e}", row.id)),
    };
    let _ = writeln!(out, "    blocking findings: {blocking}");
    let acks = match store.pending_security_escalations(row.id) {
        Ok(n) => n,
        Err(e) => die(format!("task {}: {e}", row.id)),
    };
    let _ = writeln!(out, "    pending security acks: {acks}");
    // Criterion evidence record (8A §3): the bound checks the orchestrator
    // executed for this head. Rows present ⇒ one summary line plus one
    // line per non-passing criterion; no rows ⇒ nothing (existing output
    // untouched). Advisory only — `merge_ready` never consumes this record.
    let criterion_rows = match store.criterion_results(row.id, sha) {
        Ok(rows) => rows,
        Err(e) => die(format!("task {}: {e}", row.id)),
    };
    if !criterion_rows.is_empty() {
        let passed = criterion_rows.iter().filter(|r| r.status == "pass").count();
        let _ = writeln!(
            out,
            "    criterion checks: {}/{} passed",
            passed,
            criterion_rows.len()
        );
        for r in criterion_rows.iter().filter(|r| r.status != "pass") {
            let exit = r
                .exit_code
                .map(|e| format!(" (exit {e})"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "    criterion `{}`: {}{}",
                stripped(&r.criterion),
                r.status,
                exit
            );
        }
    }
    let Some(r) = &rollup else { return };
    // Approval binding is intact once Approved and drift cannot restore it:
    // drift moves the state back to AwaitingPlanApproval (contract §7 step
    // 6), so "not pre-approval" IS "approved for the current plan".
    let plan_ok = !matches!(
        row.state,
        TaskState::Received | TaskState::Planning | TaskState::AwaitingPlanApproval
    );
    let ci_green = r.green && !r.pending && r.failed.is_empty() && r.missing.is_empty();
    let verdict = readiness(
        sha.to_string(),
        plan_ok,
        ci_green,
        reviewers_ok,
        blocking,
        acks,
    );
    if verdict.ready() {
        let _ = writeln!(out, "    merge_ready");
    } else {
        // Failing MergeReadiness fields, named as the struct names them.
        let mut waiting = Vec::new();
        if !verdict.plan_approved_for_head {
            waiting.push("plan_approved_for_head");
        }
        if !verdict.ci_green_for_head {
            waiting.push("ci_green_for_head");
        }
        if !verdict.reviewers_approved_head {
            waiting.push("reviewers_approved_head");
        }
        if verdict.open_blocking_findings != 0 {
            waiting.push("open_blocking_findings");
        }
        if verdict.pending_security_escalations != 0 {
            waiting.push("pending_security_escalations");
        }
        let _ = writeln!(out, "    waiting: {}", waiting.join(" "));
    }
}

/// `factory export laya` (M5, docs/specs/12A §2): one JSONL line per task
/// — the full machine-readable record for operator-side LLM-judge scoring.
///
/// Redaction IS a store-insert invariant for AGENT TRACES only (11A §6:
/// `factory-agent::write_trace` scrubs before the trace file exists).
/// Event payloads, findings, verdicts, and escalation summaries reach the
/// store RAW (`record_in` inserts `serde_json::to_string(event)`), and the
/// dataset ships all four — so the export scrubs every serialized line
/// against the same inventory the daemon uses for traces (registry secret
/// names resolved against this process's env, plus the GitHub token
/// content). Mechanical, not advisory: a secret pasted into a task prompt
/// can no longer ride `task_created` into a shareable file.
///
/// Residual (accepted): a secret whose VALUE is absent from the resolving
/// env and matches none of the three redactor passes still ships — the
/// same floor trace redaction has; the passes are deterministic and the
/// inventory is whatever this process can see.
fn cmd_export(db: Option<PathBuf>, out_path: PathBuf) {
    let store = open_store(db);
    let rows = match store.all_tasks() {
        Ok(r) => r,
        Err(e) => die(format!("cannot read tasks: {e}")),
    };
    let mut file = match std::fs::File::create(&out_path) {
        Ok(f) => f,
        Err(e) => die(format!("cannot open export {}: {e}", out_path.display())),
    };
    let inventory = laya_inventory();
    let refs: Vec<(&str, &str)> = inventory
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    for row in &rows {
        match laya_line(&store, row, &refs) {
            Ok(json) => {
                let _ = writeln!(file, "{json}");
            }
            Err(e) => die(format!("task {}: {e}", row.id)),
        }
    }
    println!("exported {} tasks to {}", rows.len(), out_path.display());
}

/// The export scrub inventory: every repo-declared secret NAME from the
/// registry resolved against this process's env (values the env doesn't
/// carry pair empty — the name-keyed scrub still arms), plus the GitHub
/// token content if a ladder file or `GITHUB_TOKEN` exists.
///
/// Fail-closed when the operator NAMED a registry (`FACTORY_CONFIG`
/// set): an unreadable/unparseable named registry dies instead of
/// exporting with a degraded scrub (PR #34 review — a shareable
/// dataset must never ship because a path typo disarmed the scrub).
/// With no named registry and no default file present, the degraded
/// env-token-only inventory is the honest floor and warns on stderr.
fn laya_inventory() -> Vec<(String, String)> {
    let named = std::env::var_os("FACTORY_CONFIG").is_some();
    let reg_path = pick(
        None,
        "FACTORY_CONFIG",
        &["/opt/factory/config/repos.toml", "config/repos.toml"],
    );
    let mut names: Vec<String> = Vec::new();
    match std::fs::read_to_string(&reg_path) {
        Ok(text) => match parse_registry(&text) {
            Ok(repos) => {
                for repo in repos {
                    for name in repo.secrets {
                        if !names.contains(&name) {
                            names.push(name);
                        }
                    }
                }
            }
            Err(e) => {
                if named {
                    die(format!(
                        "export: named registry {} unparseable ({e}) — refusing a degraded scrub",
                        reg_path.display()
                    ));
                }
                eprintln!(
                    "export: registry {} unparseable ({e}) — scrubbing with env token only",
                    reg_path.display()
                );
            }
        },
        Err(e) => {
            if named {
                die(format!(
                    "export: named registry {} unreadable ({e}) — refusing a degraded scrub",
                    reg_path.display()
                ));
            }
            eprintln!(
                "export: no registry at {} — scrub inventory degraded to env token",
                reg_path.display()
            );
        }
    }
    let gh_token =
        match pick_option_exists(None, "FACTORY_TOKEN_FILE", &["/run/secrets/github_token"]) {
            Some(tf) => std::fs::read_to_string(&tf)
                .unwrap_or_default()
                .trim()
                .to_string(),
            None => std::env::var("GITHUB_TOKEN").unwrap_or_default(),
        };
    secret_inventory(&names, &gh_token)
}

/// One task's JSONL line: the full record serialized, then scrubbed
/// through the store's redactor over the serialized text (a secret can
/// ride any section — prompt, event payloads, findings, escalations).
/// Pure over the store + inventory so it is testable without the CLI's
/// registry/file ladder.
fn laya_line(store: &Store, row: &TaskRow, inventory: &[(&str, &str)]) -> Result<String, String> {
    let events = store
        .replay(row.id)
        .map_err(|e| format!("task {}: {e}", row.id))?;
    // The prompt lives in the genesis event (the projection carries
    // only the state machine), and every task has that row.
    let prompt = events
        .iter()
        .find_map(|rec| match &rec.event {
            TaskEvent::TaskCreated { prompt, .. } => Some(prompt.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let outcome_regressions: Vec<TaskEvent> = events
        .iter()
        .filter(|rec| matches!(rec.event, TaskEvent::OutcomeRegression { .. }))
        .map(|rec| rec.event.clone())
        .collect();
    let plan_versions = store
        .plan_versions(row.id)
        .map_err(|e| format!("task {}: {e}", row.id))?;
    let runs = store
        .runs_for(row.id)
        .map_err(|e| format!("task {}: {e}", row.id))?;
    let findings = store
        .findings_all_with_reclass(row.id)
        .map_err(|e| format!("task {}: {e}", row.id))?;
    let verdicts = store
        .verdicts_for(row.id)
        .map_err(|e| format!("task {}: {e}", row.id))?;
    let escalations = store
        .escalations_for(row.id)
        .map_err(|e| format!("task {}: {e}", row.id))?;
    let line = serde_json::json!({
        "task_id": row.id,
        "repo": row.repo,
        "prompt": prompt,
        "tier": row.tier,
        "state": row.state,
        "events": events,
        "plan_versions": plan_versions,
        "runs": runs,
        "findings": findings
            .into_iter()
            .map(|(id, head_sha, f, reclassified_by)| {
                serde_json::json!({
                    "id": id, "head_sha": head_sha, "finding": f,
                    "reclassified_by": reclassified_by,
                })
            })
            .collect::<Vec<_>>(),
        "verdicts": verdicts
            .into_iter()
            .map(|(reviewer, head_sha, approved)| {
                serde_json::json!({
                    "reviewer": reviewer, "head_sha": head_sha, "approved": approved,
                })
            })
            .collect::<Vec<_>>(),
        "escalations": escalations
            .into_iter()
            .map(|(reason, summary)| {
                serde_json::json!({"reason": reason, "summary": summary})
            })
            .collect::<Vec<_>>(),
        "outcome_regressions": outcome_regressions,
    });
    let text = serde_json::to_string(&line).map_err(|e| format!("task {}: {e}", row.id))?;
    Ok(factory_store::redaction::redact(&text, inventory))
}

fn cmd_stop(db: Option<PathBuf>, force: bool) {
    let store = open_store(db);
    if let Err(e) = store.request_stop(force) {
        die(format!("cannot request stop: {e}"));
    }
    println!(
        "{}",
        if force {
            "force stop requested — running agents are signaled, leases released"
        } else {
            "graceful stop requested — the daemon finishes the current step, then parks"
        }
    );
}

/// `factory takeover <task>` (12A §9): append `HumanTakeover` through the
/// store's transactional apply — the daemon stops dispatching the task and
/// the branch is the human's; nothing here edits git. The dedup key is
/// task-pinned (`takeover:<id>`), so a double invocation records one
/// event, never two. An illegal transition (terminal or not-yet-running
/// state) is printed as the rejection and exits nonzero — the event was
/// never written, the projection stands.
fn cmd_takeover(db: Option<PathBuf>, task: u64) {
    let store = open_store(db);
    match store.record(task, &TaskEvent::HumanTakeover, &format!("takeover:{task}")) {
        Ok(true) => println!(
            "task {task}: takeover recorded — agent parked, branch handed to you; \
             `factory resume {task}` hands it back"
        ),
        Ok(false) => println!("task {task}: takeover already recorded"),
        // A rejected transition prints as the refusal and exits nonzero,
        // exactly like every other store fault here (the cmd_approve
        // voice): the event was rolled back, the projection never moved.
        Err(e) => die(format!("task {task}: {e}")),
    }
}

/// `factory resume <task>` (12A §9): append `AgentResume`, restoring the
/// pre-takeover state; the daemon drives it from there on its next lease,
/// and a head the human pushed meanwhile is picked up by the existing head
/// reconciler on the first watch (review.rs), not by this command. Same
/// task-pinned dedup and rejected-transition voice as takeover.
fn cmd_resume(db: Option<PathBuf>, task: u64) {
    let store = open_store(db);
    match store.record(task, &TaskEvent::AgentResume, &format!("resume:{task}")) {
        Ok(true) => println!("task {task}: resumed — daemon drives the restored state"),
        Ok(false) => println!("task {task}: resume already recorded"),
        Err(e) => die(format!("task {task}: {e}")),
    }
}

/// `factory cancel <task>`: append `CancelRequested` through the same
/// transactional apply as takeover/resume. The event is the state
/// machine's one cancellation (12A §2, `apply`: legal from every
/// non-terminal state, terminal rows error out); this verb is its only
/// human actuator — rows like `Received`/`Planning` that never reached an
/// escalation or a branch have no other way out short of the DB. The
/// dedup key is task-pinned, so a double invocation records one event.
/// After the event lands, the verb reaps the task's worktree (owner
/// decision 2026-12-11): the daemon never revisits a `Cancelled` row, so
/// the verb that makes it terminal owns the directory. The branch
/// `factory/task-<id>` survives.
fn cmd_cancel(db: Option<PathBuf>, task: u64) {
    let store = open_store(db);
    match store.record(task, &TaskEvent::CancelRequested, &format!("cancel:{task}")) {
        Ok(true) => println!("task {task}: cancelled — row is terminal (`Cancelled`)"),
        Ok(false) => println!("task {task}: cancellation already recorded"),
        Err(e) => die(format!("task {task}: {e}")),
    }
    // Reap on the already-recorded path too: re-running `cancel` is the
    // repair for a half-cleaned leftover. Cleanup failure prints, never
    // re-dies — the event is already on the log.
    reap_worktree(&store, task, &load_registry(None));
}

/// One outcome observation on a regressed row, shaped for the proposal
/// print and the drafted prompt alike: the observation's timestamp, its
/// observed SHA, and the watcher's summary.
#[derive(Debug)]
struct FollowupObservation {
    at: String,
    observed_sha: String,
    summary: String,
}

/// The regressed row's facts once every gate has passed: its repo and its
/// outcome observations.
#[derive(Debug)]
struct FollowupFacts {
    repo: String,
    observations: Vec<FollowupObservation>,
}

/// What `followup_gates` found: the gate verdict, not an error type — the
/// three outcomes the verb prints differently.
#[derive(Debug)]
enum FollowupGate {
    /// Every gate passed: the facts the act needs.
    Go(FollowupFacts),
    /// Idempotent re-run: the proposal already exists on the log.
    AlreadyProposed { followup_task_id: u64 },
    /// Refusal: operator-facing reason; nothing was written.
    Refuse(String),
}

/// The outcome observations on a replayed log, oldest first.
fn outcome_observations(log: &[Recorded]) -> Vec<FollowupObservation> {
    log.iter()
        .filter_map(|rec| match &rec.event {
            TaskEvent::OutcomeRegression {
                observed_sha,
                summary,
                ..
            } => Some(FollowupObservation {
                at: rec.at.to_rfc3339(),
                observed_sha: observed_sha.clone(),
                summary: summary.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// The id of the follow-up this log already proposed, if any.
fn proposed_followup_id(log: &[Recorded]) -> Option<u64> {
    log.iter().find_map(|rec| match &rec.event {
        TaskEvent::FollowUpProposed { followup_task_id } => Some(*followup_task_id),
        _ => None,
    })
}

/// The read-only gate walk `factory followup` runs BEFORE any write, in
/// the plan's order: the row exists and is `Merged`; the registry entry is
/// schedulable (the daemon's claim walk skips unknown-repo and
/// unschedulable rows forever — a task created against them would be a
/// zombie, so the verb refuses where `cmd_run` refuses); the log carries
/// ≥1 `OutcomeRegression` and no `FollowUpProposed`. `Refuse` carries the
/// operator-facing reason; nothing is written on that path. Kept separate
/// from `cmd_followup` (which dies on refusal, exiting the process) so the
/// refusal cases are testable in-process.
fn followup_gates(store: &Store, task: u64, config: Option<PathBuf>) -> FollowupGate {
    let rows = match store.all_tasks() {
        Ok(r) => r,
        Err(e) => return FollowupGate::Refuse(format!("cannot read tasks: {e}")),
    };
    let Some(row) = rows.iter().find(|r| r.id == task) else {
        return FollowupGate::Refuse(format!("task {task}: no such task"));
    };
    if row.state != TaskState::Merged {
        return FollowupGate::Refuse(format!(
            "task {task}: {:?} is not Merged — only merged tasks regress",
            row.state
        ));
    }
    // Registry gates, the exact composition `cmd_run` runs: one read feeds
    // both the repos parse and the `[settings]` gate.
    let config_path = registry_path(config);
    let registry_text = match std::fs::read_to_string(&config_path) {
        Ok(t) => t,
        Err(e) => {
            return FollowupGate::Refuse(format!(
                "cannot read registry {}: {e}",
                config_path.display()
            ))
        }
    };
    let repos = match parse_registry(&registry_text) {
        Ok(r) => r,
        Err(e) => return FollowupGate::Refuse(format!("registry parse: {e}")),
    };
    let Some(cfg) = find(&repos, &row.repo) else {
        return FollowupGate::Refuse(format!(
            "repo {:?} not in registry (have: {:?}) — the daemon claim walk \
             would skip a follow-up task against it forever",
            row.repo,
            repos.iter().map(|r| &r.name).collect::<Vec<_>>()
        ));
    };
    if let Err(reason) = schedulable(&load_settings(&registry_text), cfg) {
        return FollowupGate::Refuse(reason);
    }
    let log = match store.replay(task) {
        Ok(l) => l,
        Err(e) => return FollowupGate::Refuse(format!("task {task}: {e}")),
    };
    if let Some(n) = proposed_followup_id(&log) {
        return FollowupGate::AlreadyProposed {
            followup_task_id: n,
        };
    }
    let observations = outcome_observations(&log);
    if observations.is_empty() {
        return FollowupGate::Refuse(format!(
            "task {task}: no outcome_regression event on the log — nothing regressed"
        ));
    }
    FollowupGate::Go(FollowupFacts {
        repo: row.repo.clone(),
        observations,
    })
}

/// The drafted follow-up prompt (the plan's fixed shape): every
/// observation line, the original task prompt, the instruction.
/// Mechanical — the planner gets context via Trilium/repo as always, but
/// the prompt is self-contained.
fn draft_followup_prompt(task: u64, facts: &FollowupFacts, original_prompt: &str) -> String {
    let mut out = format!(
        "Follow-up for task {task} ({}): post-merge outcome regression.\n\nObservations on task {task}:\n",
        facts.repo
    );
    for obs in &facts.observations {
        out.push_str(&format!(
            "- {} ({}): {}\n",
            obs.at, obs.observed_sha, obs.summary
        ));
    }
    out.push_str(&format!(
        "\nOriginal task prompt:\n{original_prompt}\n\nInvestigate the regression and ship the fix.\n"
    ));
    out
}

/// `factory followups`: the outcome loop's proposal list — a pure log
/// walk (no registry read, no writes): every `Merged` row carrying ≥1
/// `OutcomeRegression` and no `FollowUpProposed` gets a proposal block —
/// task, repo, every observation, and the drafted prompt
/// `factory followup <task>` would commit.
fn cmd_followups(db: Option<PathBuf>, out: &mut impl Write) {
    let store = open_store(db);
    let rows = match store.all_tasks() {
        Ok(r) => r,
        Err(e) => die(format!("cannot read tasks: {e}")),
    };
    let mut pending = 0usize;
    for row in rows.into_iter().filter(|r| r.state == TaskState::Merged) {
        let log = match store.replay(row.id) {
            Ok(l) => l,
            Err(e) => die(format!("task {}: {e}", row.id)),
        };
        let observations = outcome_observations(&log);
        if observations.is_empty() || proposed_followup_id(&log).is_some() {
            continue;
        }
        let original_prompt = match store.task_prompt(row.id) {
            Ok(p) => p,
            Err(e) => die(format!("task {}: {e}", row.id)),
        };
        let facts = FollowupFacts {
            repo: row.repo.clone(),
            observations,
        };
        pending += 1;
        let _ = writeln!(
            out,
            "task {} ({}): {} outcome regression(s), no follow-up proposed",
            row.id,
            row.repo,
            facts.observations.len()
        );
        for obs in &facts.observations {
            let _ = writeln!(
                out,
                "  - {} ({}): {}",
                obs.at, obs.observed_sha, obs.summary
            );
        }
        let _ = writeln!(out, "drafted prompt:");
        // Same `| ` gutter the status escalation packets print: the draft
        // is a review artifact here; `factory followup <task>` commits it
        // verbatim, unprefixed.
        for line in draft_followup_prompt(row.id, &facts, &original_prompt).lines() {
            let _ = writeln!(out, "  | {line}");
        }
        let _ = writeln!(out, "propose: factory followup {}", row.id);
        let _ = writeln!(out);
    }
    if pending == 0 {
        let _ = writeln!(out, "no pending follow-up proposals");
    }
}

/// `factory followup <task>`: the outcome loop's human actuator (gap 11's
/// approval gate). Ordered so nothing is written before every gate passes
/// (the `cmd_run` discipline): gates (row + registry + log), then
/// `create_task`, then the `FollowUpProposed` marker under dedup
/// `followup:<task>`. The follow-up is a plain `Received` row: the daemon
/// plans it on its next tick and it parks for plan approval — task
/// creation stays human (daemon-auto-created tasks are gap P1.4's front
/// door, a different gap).
fn cmd_followup(db: Option<PathBuf>, task: u64, config: Option<PathBuf>, out: &mut impl Write) {
    let store = open_store(db);
    let facts = match followup_gates(&store, task, config) {
        FollowupGate::Go(f) => f,
        FollowupGate::AlreadyProposed { followup_task_id } => {
            // Idempotent re-run (the `cmd_cancel` pattern): the proposal
            // exists, nothing is created a second time.
            let _ = writeln!(
                out,
                "task {task}: follow-up already proposed as task {followup_task_id}"
            );
            return;
        }
        FollowupGate::Refuse(reason) => die(reason),
    };
    let original_prompt = match store.task_prompt(task) {
        Ok(p) => p,
        Err(e) => die(format!("task {task}: {e}")),
    };
    let prompt = draft_followup_prompt(task, &facts, &original_prompt);
    let new = match store.create_task(&prompt, &facts.repo) {
        Ok(id) => id,
        Err(e) => die(format!("cannot create follow-up task: {e}")),
    };
    match store.record(
        task,
        &TaskEvent::FollowUpProposed {
            followup_task_id: new,
        },
        &format!("followup:{task}"),
    ) {
        Ok(true) => {
            let _ = writeln!(
                out,
                "task {task}: follow-up proposed as task {new} ({repo}) — \
                 the daemon plans it next tick; it parks for plan approval \
                 (factory approve {new})",
                repo = facts.repo
            );
        }
        Ok(false) => {
            // A concurrent verb won the dedup race: the created task has
            // no proposal marker, and no rollback primitive exists. Loud,
            // with the id first — single-operator race, the human resolves.
            die(format!(
                "task {task}: follow-up task {new} was created, but a concurrent \
                 `factory followup {task}` won the dedup race — keep it or \
                 `factory cancel {new}`"
            ));
        }
        Err(e) => die(format!(
            "task {task}: {e} — follow-up task {new} was created before the rejection"
        )),
    }
}

/// `factory cleanup`: one housekeeping sweep on demand (12A §11) — the
/// operator's handle for the daemon's hourly pass (post-crash, drills,
/// before a disk-pressure scare). The rules are the daemon's exact rules
/// (`factory-orchestrator::cleanup`): only the `factory-task*` namespace,
/// removal only on mechanical proof of orphanhood, dangling images only.
/// `--build-cache` adds `docker builder prune` — the quarterly ops item,
/// opt-in because it costs the next build its cache. Per-action failures
/// print and exit 1; the sweep itself is never all-or-nothing.
fn cmd_cleanup(db: Option<PathBuf>, build_cache: bool) {
    let store = open_store(db);
    match factory_orchestrator::cleanup::sweep(&store, build_cache, &mut io::stdout()) {
        Ok(report) => {
            if !report.errors.is_empty() {
                // The per-action errors already printed; the exit code
                // says the sweep did not fully land.
                std::process::exit(1);
            }
        }
        Err(e) => die(format!("cleanup: {e}")),
    }
}

/// The cancel path's cleanup: registry-driven (the repo entry names the
/// checkout and the worktrees root — the same two knobs `create_worktree`
/// used), branch untouched. Prints the outcome; never fails the verb.
fn reap_worktree(store: &Store, task: u64, repos: &[RepoConfig]) {
    let row = match store.all_tasks() {
        Ok(rows) => rows.into_iter().find(|r| r.id == task),
        Err(e) => {
            println!("task {task}: worktree cleanup skipped — store read failed: {e}");
            return;
        }
    };
    let Some(row) = row else {
        println!("task {task}: worktree cleanup skipped — no such task");
        return;
    };
    let Some(cfg) = find(repos, &row.repo) else {
        println!(
            "task {task}: worktree cleanup skipped — repo `{}` not in the registry",
            row.repo
        );
        return;
    };
    let path = worktree_path(&cfg.worktrees_root.to_string_lossy(), &row.repo, task);
    if !path.exists() {
        println!("task {task}: no worktree to reap ({})", path.display());
        return;
    }
    match remove_worktree(&cfg.checkout, &path) {
        Ok(()) => println!("task {task}: worktree reaped ({})", path.display()),
        Err(e) => println!("task {task}: worktree cleanup FAILED — {e}"),
    }
}

fn cmd_daemon(db: Option<PathBuf>) {
    let store = open_store(db);
    // Web UI boot overlay (Q3): saved env overrides ride the process env
    // BEFORE anything reads it (the PrAgentCfg / llm_endpoint / worker_dir
    // ladders), then the settings baseline seeds from the baked
    // registry/prompts, the pending DB values overlay onto them, the
    // EFFECTIVE registry/prompts materialize back into the container-local
    // baked paths (atomically, and only when overrides exist), and the boot
    // snapshot records what loaded. The per-tick `[settings]` re-read and
    // every `read_prompt_file` then see effective values with zero
    // orchestrator changes; a `docker compose restart` re-materializes from
    // the DB (idempotent merge). Host-side `docker cp` registry edits are
    // superseded by the DB overlay at the next restart — that is Q3's
    // intent: the toml is the bootstrap seed only.
    match factory_store::settings::apply_env_overrides(&store) {
        Ok(names) if !names.is_empty() => eprintln!(
            "factory daemon: applied saved env override(s): {}",
            names.join(", ")
        ),
        Ok(_) => {}
        Err(e) => die(format!("settings env overrides: {e}")),
    }
    // Overlay/seed failure on an existing DB dies loudly (consistent with
    // `load_registry`); an empty store with no overrides behaves exactly as
    // before (the baked files are never rewritten).
    daemon_settings_overlay(&store).unwrap_or_else(|e| die(format!("settings overlay: {e}")));
    let repos = load_registry(None);
    let (gh, _credential) = resolve_gh(None);
    let (ssh_key, known_hosts) = ssh_paths(None, None);
    let worker = match Worker::new(repos, store, gh, ssh_key, known_hosts) {
        Ok(w) => w,
        Err(e) => die(format!("worker: {e}")),
    };
    match worker.run_forever(&mut io::stdout()) {
        // The self-deploy exit (M6 P1, 13A §3): 75 = EX_TEMPFAIL. The
        // compose `restart: unless-stopped` policy is the mechanism that
        // brings a fresh container up (it restarts on any code); 75 is the
        // honest record of WHY the daemon left, readable in
        // `docker inspect --format '{{.State.ExitCode}}'` and the event log.
        Ok(DaemonExit::RestartRequested) => std::process::exit(DAEMON_RESTART_EXIT),
        Ok(DaemonExit::Stopped) => {}
        Err(e) => die(format!("worker: {e}")),
    }
}

/// `factory foreman` (15A §3.2): no subcommand runs the watcher loop —
/// the same forever shape as `daemon` (compose `restart: unless-stopped`
/// owns restarts). The store path ladder is the CLI's (`open_store`);
/// the loop and every sweep live in factory-foreman.
fn cmd_foreman(db: Option<PathBuf>, action: Option<ForemanAction>) {
    match action {
        None => cmd_foreman_run(db),
        Some(ForemanAction::Status) => cmd_foreman_status(db, &mut io::stdout()),
        Some(ForemanAction::Pause) => cmd_foreman_pause(db, true),
        Some(ForemanAction::Resume) => cmd_foreman_pause(db, false),
    }
}

fn cmd_foreman_run(db: Option<PathBuf>) {
    let store = open_store(db);
    if let Err(e) = factory_foreman::watcher::run(&store, &mut io::stdout()) {
        die(format!("foreman: {e}"));
    }
}

fn cmd_foreman_status(db: Option<PathBuf>, out: &mut impl Write) {
    let store = open_store(db);
    if let Err(e) = factory_foreman::watcher::status(&store, Utc::now(), out) {
        die(format!("foreman status: {e}"));
    }
}

/// The pause kill-switch (15A §3.4): pause/resume flip the persisted
/// `paused` control flag the watcher reads every tick; P0 has no acts to
/// suspend yet — the flag is the contract P3's act engine gates on.
fn cmd_foreman_pause(db: Option<PathBuf>, paused: bool) {
    let store = open_store(db);
    match factory_foreman::watcher::set_pause(&store, paused) {
        Ok(()) => println!(
            "foreman {} (act gate; watching continues)",
            if paused { "paused" } else { "resumed" }
        ),
        Err(e) => die(format!("foreman: {e}")),
    }
}

/// `factory ask` polling knobs (15A §7): the watcher answers on its next
/// tick, so the terminal blocks on a short poll — 2 s between answer-table
/// reads, 120 s total. Past that the question simply stays pending (the
/// foreman posts it to Discord when it answers).
const ASK_POLL_SECS: u64 = 2;
const ASK_TIMEOUT_SECS: u64 = 120;

/// The CLI actor identity (15A §7): `cli:<$USER>` — the audit distinguishes
/// a terminal ask from a Discord `/ask` (which carries the bridge actor).
/// An unset `$USER` degrades to `cli:cli`; the surface still names where
/// the question came from.
fn cli_actor() -> String {
    format!(
        "cli:{}",
        std::env::var("USER").unwrap_or_else(|_| "cli".into())
    )
}

/// The record half of `cmd_ask` (15A §7): one `foreman_questions` row —
/// actor `cli:<$USER>`, surface `cli`, ctx empty (Discord questions carry
/// the channel/thread ctx; the terminal has none), status `pending`.
fn record_ask(store: &Store, question: &str, task: Option<u64>) -> Result<u64, StoreError> {
    store.foreman_record_question(&cli_actor(), "cli", task, question, "")
}

/// Block on the answer to question `qid`: read the answer table every
/// `poll_secs` until a row exists or `timeout_secs` elapse. `Ok(Some)` =
/// the first answer; `Ok(None)` = timed out, still pending. The first read
/// happens before any sleep, so an already-answered question returns at
/// once; the loop is extracted from `cmd_ask` so tests drive it with
/// 0/1-second knobs instead of sleeping the real 120 s.
fn poll_answer(
    store: &Store,
    question_id: u64,
    timeout_secs: u64,
    poll_secs: u64,
) -> Result<Option<ForemanAnswer>, StoreError> {
    let start = std::time::Instant::now();
    loop {
        let answers = store.foreman_answers_for(question_id)?;
        if let Some(answer) = answers.into_iter().next() {
            return Ok(Some(answer));
        }
        if start.elapsed().as_secs() >= timeout_secs {
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_secs(poll_secs));
    }
}

/// The answer block `cmd_ask` prints: the answer text (control characters
/// stripped — it is model output reaching the terminal, the same rule as
/// escalation/finding text), then the attribution tail: source, question
/// id, elapsed seconds. Extracted from the handler so the behavior test
/// asserts the printed shape without the 120 s wait.
fn print_answer(answer: &ForemanAnswer, elapsed_secs: u64, out: &mut impl Write) {
    let _ = writeln!(out, "{}", stripped(&answer.text));
    let _ = writeln!(
        out,
        "— answered by {}, question #{} ({}s)",
        answer.source, answer.question_id, elapsed_secs
    );
}

/// `factory ask` (15A §7): the terminal-surface equivalent of the Discord
/// Q&A — write the question, wait for the foreman, print the answer. The
/// question row is the audit (actor `cli:<$USER>`, surface `cli`); the
/// wait is a bounded poll because the watcher answers on its own tick.
/// Exit codes: 0 answered; 1 timed out (the question stays pending);
/// store failure dies (exit 2, the `die` convention).
fn cmd_ask(db: Option<PathBuf>, question: String, task: Option<u64>) {
    let store = open_store(db);
    let qid = match record_ask(&store, &question, task) {
        Ok(qid) => qid,
        Err(e) => die(format!("ask: {e}")),
    };
    println!("question #{qid} recorded — waiting for the foreman…");
    let _ = io::stdout().flush();
    let start = std::time::Instant::now();
    match poll_answer(&store, qid, ASK_TIMEOUT_SECS, ASK_POLL_SECS) {
        Ok(Some(answer)) => {
            print_answer(&answer, start.elapsed().as_secs(), &mut io::stdout());
        }
        Ok(None) => {
            eprintln!(
                "no answer within {ASK_TIMEOUT_SECS} s — question #{qid} stays pending; \
                 the foreman will post it to Discord when it answers"
            );
            std::process::exit(1);
        }
        Err(e) => die(format!("ask: {e}")),
    }
}

/// The prompts-dir ladder for the settings materialization: the worker's
/// `worker_dir` ladder mirrored exactly (flag/env knob, then first existing
/// candidate, then the stated default) — the worker reads the same paths, so
/// the materialized bytes are the bytes the worker consumes.
fn settings_prompts_dir(explicit: Option<PathBuf>) -> PathBuf {
    pick(
        explicit,
        "FACTORY_PROMPTS_DIR",
        &["/opt/factory/prompts", "prompts"],
    )
}

/// The prompt seed set: every `*.md` under the prompts dir except
/// README.md — the five `AgentRole::prompt_file` roles plus `qa.md`. A
/// missing dir seeds nothing (not an error).
fn read_prompt_seed(prompts_dir: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut files = BTreeMap::new();
    let rd = match std::fs::read_dir(prompts_dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(files),
    };
    for entry in rd {
        let entry = entry.map_err(|e| format!("prompts dir {}: {e}", prompts_dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem == "README" {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("prompt {}: {e}", path.display()))?;
        files.insert(stem.to_string(), text);
    }
    Ok(files)
}

/// Atomic write: temp file beside the target + rename — a crash mid-write
/// never leaves a half registry/prompts file at a baked path.
fn atomic_write(path: &Path, text: &str) -> Result<(), String> {
    let tmp = PathBuf::from(format!("{}.{}.tmp", path.display(), std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {} -> {}: {e}", tmp.display(), path.display())
    })
}

/// The daemon boot settings step (web UI plan Q3), split from `cmd_daemon`
/// so a test can drive it over temp-dir seed files. See `cmd_daemon` for the
/// failure semantics.
fn daemon_settings_overlay(store: &Store) -> Result<(), String> {
    daemon_settings_overlay_at(store, &registry_path(None), &settings_prompts_dir(None))
}

fn daemon_settings_overlay_at(
    store: &Store,
    registry: &Path,
    prompts_dir: &Path,
) -> Result<(), String> {
    let registry_text = std::fs::read_to_string(registry)
        .map_err(|e| format!("cannot read registry {}: {e}", registry.display()))?;
    let prompt_files = read_prompt_seed(prompts_dir)?;
    factory_store::settings::seed_if_empty(store, &registry_text, &prompt_files)
        .map_err(|e| format!("settings seed: {e}"))?;
    let mut repos = parse_registry(&registry_text).map_err(|e| format!("registry parse: {e}"))?;
    let mut settings_doc = load_settings(&registry_text);
    let mut prompts = prompt_files;
    let effective =
        factory_store::settings::overlay(store, &mut repos, &mut settings_doc, &mut prompts)
            .map_err(|e| format!("settings overlay: {e}"))?;
    // Materialize ONLY when overrides exist: an empty store (or env/prompt-
    // only rows) leaves the baked files byte-identical — they are never
    // rewritten, so "seed only == baked file" holds trivially.
    if factory_store::settings::has_document_overrides(store)
        .map_err(|e| format!("settings overrides: {e}"))?
    {
        let text = factory_store::settings::materialize_registry_text(
            &effective.repos,
            &effective.settings,
        )
        .map_err(|e| format!("materialize registry: {e}"))?;
        atomic_write(registry, &text)?;
    }
    if factory_store::settings::has_prompt_overrides(store)
        .map_err(|e| format!("settings overrides: {e}"))?
    {
        for row in effective
            .pending
            .iter()
            .filter(|p| p.category == factory_store::settings::CAT_PROMPT)
        {
            let text = effective
                .prompts
                .get(&row.key)
                .cloned()
                .ok_or_else(|| format!("prompt {} missing from the effective set", row.key))?;
            atomic_write(&prompts_dir.join(format!("{}.md", row.key)), &text)?;
        }
    }
    factory_store::settings::record_boot_snapshot(store, &effective)
        .map_err(|e| format!("boot snapshot: {e}"))?;
    Ok(())
}

/// `factory web` (docs/web-ui.md): the web interface — dashboards, task
/// actions, settings editing — one Rust HTTP service off the same image.
/// Compose-network-internal port 4380 only (Q9: no published port by
/// construction); Caddy is the only entry point (Q4). The service reads and
/// writes the shared SQLite volume through factory-store transactions and
/// NEVER writes config/repos.toml, prompts/, or compose.yaml on the host
/// (Q3): settings are DB-persisted, the daemon materializes them at boot.
fn cmd_web(
    db: Option<PathBuf>,
    port: u16,
    config: Option<PathBuf>,
    prompts_dir: Option<PathBuf>,
    checkout: Option<PathBuf>,
) {
    let store = open_store(db);
    // Seed the settings baseline when the store is empty: the web may boot
    // before the daemon's first boot, and `seed_if_empty` is
    // transaction-guarded (one winner). An unreadable registry ladder skips
    // the seed — the UI degrades to "no baseline" rather than dying.
    match std::fs::read_to_string(registry_path(config.clone())) {
        Ok(registry_text) => {
            let prompts = read_prompt_seed(&settings_prompts_dir(prompts_dir)).unwrap_or_default();
            if let Err(e) = factory_store::settings::seed_if_empty(&store, &registry_text, &prompts)
            {
                eprintln!("factory web: settings seed skipped: {e}");
            }
        }
        Err(e) => eprintln!("factory web: settings seed skipped (registry unreadable): {e}"),
    }
    let checkout = pick(checkout, "FACTORY_CHECKOUT", &["/root/factory", "factory"]);
    if let Err(e) = factory_web::serve(factory_web::Config {
        store,
        port,
        config,
        checkout,
    }) {
        die(format!("web: {e}"));
    }
}

/// `factory discord-bridge` (14A): config ladder mirrors the registry's
/// (explicit flag, then env, then the mounted secret path). A missing or
/// unparseable config is a loud exit — the sidecar must never run mute
/// with an empty allowlist. Runs until killed (compose restart policy);
/// the tokio runtime lives here so the rest of the CLI stays sync.
fn cmd_discord_bridge(db: Option<PathBuf>, config: Option<PathBuf>) {
    let path = config
        .or_else(|| std::env::var_os("FACTORY_DISCORD_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/run/secrets/discord-bridge.toml"));
    let cfg = match factory_discord::BridgeConfig::load(&path) {
        Ok(c) => c,
        Err(e) => die(format!("discord-bridge: {e}")),
    };
    let store = open_store(db);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => die(format!("discord-bridge: runtime: {e}")),
    };
    if let Err(e) = runtime.block_on(factory_discord::run_bridge(store, cfg)) {
        die(format!("discord-bridge: {e}"));
    }
}

/// The registry's `deploy.driver` string parsed into the crate's driver:
/// kebab-case names only ("docker-ssh" | "self"); anything else is the
/// config-failure path (exit 2, ZERO remote calls) — a typo'd transport in
/// the policy file stops the deploy, it never silently picks one.
fn parse_deploy_driver(s: &str) -> Result<Driver, ConfigError> {
    serde_json::from_value::<Driver>(serde_json::Value::String(s.to_string())).map_err(|_| {
        ConfigError(vec![format!(
            "deploy.driver {s:?} — expected docker-ssh or self"
        )])
    })
}

/// The M5 deploy-target resolution chain (the wiring contract): hard-coded
/// crate defaults < daemon env (DEPLOY_HOST, DEPLOY_ACTOR, every DEPLOY_*
/// override) < the registry's `[repos.deploy]` sub-table — deploy ownership
/// is repo policy, not a laptop-side whim. Two keys live in env ONLY:
/// `host` (a machine address is not registry policy and is unknown at merge
/// time — unset + docker-ssh is the loud exit-2 path) and `deploy_actor`
/// (identity, never policy). When the registry names a driver it is
/// exported to DEPLOY_DRIVER before the env read so the docker-ssh host
/// preflight judges the FINAL driver: a registry-`self` repo deploys
/// without DEPLOY_HOST, and a typo'd driver name fails from the env read
/// naming itself. The merged spec re-validates: config failure = exit 2,
/// zero remote calls. `key_path` gets the same tilde discipline the env
/// value has (`expand_tilde` — it is the local `ssh -i` identity file).
/// `require_host=false` is the `--dry-run` path: the promise is ZERO
/// remote calls, so printing the resolved spec must not demand the host
/// VALUE — the guard still fires on any stage that talks (and again in
/// `SshRunner::new`).
fn resolve_deploy_spec(deploy: &DeployCfg, require_host: bool) -> Result<DeploySpec, ConfigError> {
    if let Some(d) = deploy.driver.as_deref() {
        let _ = parse_deploy_driver(d)?;
        std::env::set_var("DEPLOY_DRIVER", d);
    }
    let mut spec = DeploySpec::from_env_and_defaults_unvalidated()?;
    if let Some(d) = deploy.driver.as_deref() {
        spec.driver = parse_deploy_driver(d)?;
    }
    if let Some(v) = &deploy.dir {
        spec.dir = v.clone();
    }
    if let Some(v) = &deploy.repo_url {
        spec.repo_url = v.clone();
    }
    if let Some(v) = &deploy.image_repo {
        spec.image_repo = v.clone();
    }
    if let Some(v) = &deploy.base_branch {
        spec.base_branch = v.clone();
    }
    if let Some(v) = &deploy.user {
        spec.user = v.clone();
    }
    if let Some(v) = &deploy.key_path {
        spec.key_path = expand_tilde(v);
    }
    if require_host {
        spec.validate()?;
    }
    Ok(spec)
}

/// The runner the stage talks through: docker-ssh ⇒ [`SshRunner::new`]
/// (re-validates the host — exit-2 semantics, zero remote calls); self ⇒
/// the crate's [`LocalRunner`] running `sh -c` in place (`host: None` is
/// legitimate for this driver; see the `self` stage's OPS CAVEAT).
fn deploy_runner(spec: &DeploySpec) -> Result<Box<dyn Runner>, ConfigError> {
    match spec.driver {
        Driver::DockerSsh => Ok(Box::new(SshRunner::new(spec)?)),
        // The self driver validates too (2026-12-11 audit): its LocalRunner
        // runs `sh -c` templates interpolating the same unquoted registry
        // strings, so the charset gate must not stop at the ssh seam.
        // Host PRESENCE stays docker-ssh-only (validate enforces that
        // itself); this is the character class, for every driver.
        Driver::SelfDriver => {
            spec.validate()?;
            Ok(Box::new(LocalRunner::new()))
        }
    }
}

fn driver_name(d: Driver) -> &'static str {
    match d {
        Driver::DockerSsh => "docker-ssh",
        Driver::SelfDriver => "self",
    }
}

/// `factory deploy <repo> <stage>` (M5 deploy ownership): resolve the
/// target through the registry sub-table + env chain, run the stage through
/// the deploy crate, and pass the crate's exit codes through VERBATIM —
/// build/deploy/rollback 0 ok / 1 remote failure / 2 config-preflight
/// (zero remote calls); verify 0 PASS / 1 FAIL / 2 config, the verdict's
/// own mapping. stdout is streamed verbatim: SHA=/SHORT=/IMAGE= and
/// CONTAINER/DIGEST tails, the DEPLOYED line, the verify JSON verdict —
/// the scheduler pipes these unchanged (review-guide/deploy-ssh.md).
fn cmd_deploy(repo: &str, config: Option<PathBuf>, stage: DeployStage) -> ! {
    let repos = load_registry(config);
    let cfg = match find(&repos, repo) {
        Some(c) => c,
        None => die(format!(
            "deploy: unknown repo {repo:?} — the registry has: {}",
            repos
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    };
    let deploy = match cfg.deploy.as_ref() {
        Some(d) => d,
        None => die(format!(
            "deploy: repo {repo:?} has no [repos.deploy] sub-table — the deploy target is unowned; add driver/dir/repo_url/base_branch to config/repos.toml first (M5 deploy ownership: absence is never a guess)"
        )),
    };
    let dry_run = match &stage {
        DeployStage::Build { dry_run, .. }
        | DeployStage::Deploy { dry_run, .. }
        | DeployStage::Rollback { dry_run }
        | DeployStage::Verify { dry_run }
        | DeployStage::SelfDeploy { dry_run } => *dry_run,
    };
    // --dry-run resolves the SAME chain but without the host guard: zero
    // remote calls includes zero demands for a value it will never use.
    let spec = match resolve_deploy_spec(deploy, !dry_run) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("deploy: {e}");
            std::process::exit(e.exit_code());
        }
    };
    let stage_label = match &stage {
        DeployStage::Build { .. } => "build",
        DeployStage::Deploy { .. } => "deploy",
        DeployStage::Rollback { .. } => "rollback",
        DeployStage::Verify { .. } => "verify",
        DeployStage::SelfDeploy { .. } => "self",
    };
    // A stage belongs to its driver: build/deploy are the docker-ssh
    // transport's (the self artifact is the clone, not an image); `self`
    // is the self driver's in-place git + systemd dance. `verify` and
    // `rollback` speak BOTH: verify has verify_self, and rollback bounces
    // the deploy history on both transports — compose-up for docker-ssh,
    // detached checkout for self (both read the same .deploy-history;
    // finding 5 wired the self side).
    let required = match &stage {
        DeployStage::Build { .. } | DeployStage::Deploy { .. } => Some(Driver::DockerSsh),
        DeployStage::SelfDeploy { .. } => Some(Driver::SelfDriver),
        DeployStage::Rollback { .. } | DeployStage::Verify { .. } => None,
    };
    if let Some(d) = required {
        if spec.driver != d {
            let e = ConfigError(vec![format!(
                "repo {repo:?} deploys with driver {}; the `{stage_label}` stage belongs to {d_name} — pick the stage your [repos.deploy] driver serves",
                driver_name(spec.driver),
                d_name = driver_name(d)
            )]);
            eprintln!("deploy: {e}");
            std::process::exit(e.exit_code());
        }
    }
    let ref_name = match &stage {
        DeployStage::Build { r#ref, .. } => {
            r#ref.clone().unwrap_or_else(|| spec.base_branch.clone())
        }
        _ => String::new(),
    };
    let sha = match &stage {
        DeployStage::Deploy { sha, .. } => match sha.as_deref() {
            Some(s) => s.to_string(),
            None => {
                let e = ConfigError(vec![
                    "deploy: the `deploy` stage needs --sha <full-sha> — the SHA= tail printed by `build`".to_string(),
                ]);
                eprintln!("deploy: {e}");
                std::process::exit(e.exit_code());
            }
        },
        _ => String::new(),
    };
    if dry_run {
        let planned = match &stage {
            DeployStage::Build { .. } => format!("build {ref_name}"),
            DeployStage::Deploy { .. } => format!("deploy {sha}"),
            DeployStage::Rollback { .. } => {
                "rollback (second-to-last .deploy-history entry)".to_string()
            }
            DeployStage::Verify { .. } => "verify (post-deploy gate)".to_string(),
            DeployStage::SelfDeploy { .. } => format!(
                "self-deploy (fast-forward {} to origin/{} + arm the daemon restart)",
                spec.dir, spec.base_branch
            ),
        };
        // Names and paths only — never a secret VALUE (deploy-ssh.md
        // invariant); host/user/key_path are addresses, not credentials.
        println!("deploy dry-run for repo {repo:?} — resolved spec, ZERO remote calls");
        println!("  stage:       {planned}");
        println!("  driver:      {}", driver_name(spec.driver));
        println!(
            "  runner:      {}",
            match spec.driver {
                Driver::DockerSsh => "ssh to the deploy host (SshRunner)",
                Driver::SelfDriver => "local shell in place (LocalRunner)",
            }
        );
        println!(
            "  host:        {}",
            spec.host.clone().unwrap_or_else(|| match spec.driver {
                Driver::DockerSsh => "<unset — talking stages exit 2 until DEPLOY_HOST \
                                      reaches this container: `docker compose run -e \
                                      DEPLOY_HOST …` or the shell env (docs/deploy-host.md)>"
                    .to_string(),
                Driver::SelfDriver => "<unset — the self driver runs in place>".to_string(),
            })
        );
        println!("  user:        {}", spec.user);
        println!("  key_path:    {}", spec.key_path);
        println!("  dir:         {}", spec.dir);
        println!("  repo_url:    {}", spec.repo_url);
        println!("  image_repo:  {}", spec.image_repo);
        println!("  base_branch: {}", spec.base_branch);
        std::process::exit(0);
    }
    let runner = match deploy_runner(&spec) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("deploy: {e}");
            std::process::exit(e.exit_code());
        }
    };
    // The crate prints its own machine tails and status lines; forwarding
    // them verbatim IS the scheduler contract (SHA=/IMAGE=/CONTAINER/
    // DIGEST/DEPLOYED/verify JSON). Nothing here re-formats them.
    let mut out = |line: &str| println!("{line}");
    match stage {
        DeployStage::Build { .. } => {
            if let Err(e) = build_ref(runner.as_ref(), &spec, &ref_name, &mut out) {
                eprintln!("deploy: {e}");
                std::process::exit(e.exit_code());
            }
        }
        DeployStage::Deploy { .. } => {
            if let Err(e) = deploy_sha(runner.as_ref(), &spec, &sha, &mut out) {
                eprintln!("deploy: {e}");
                std::process::exit(e.exit_code());
            }
        }
        DeployStage::Rollback { .. } => {
            // Same history-bounce semantics on both transports; the self
            // driver checks the target out detached, docker-ssh bounces
            // the compose stack (finding 5).
            match spec.driver {
                Driver::DockerSsh => {
                    if let Err(e) = rollback(runner.as_ref(), &spec, &mut out) {
                        eprintln!("deploy: {e}");
                        std::process::exit(e.exit_code());
                    }
                }
                Driver::SelfDriver => {
                    if let Err(e) = self_rollback(runner.as_ref(), &spec, &mut out) {
                        eprintln!("deploy: {e}");
                        std::process::exit(e.exit_code());
                    }
                }
            }
        }
        DeployStage::SelfDeploy { .. } => {
            if let Err(e) = self_deploy(runner.as_ref(), &spec, &mut out) {
                eprintln!("deploy: {e}");
                std::process::exit(e.exit_code());
            }
        }
        DeployStage::Verify { .. } => {
            // The self restart is armed with a 2s delay; verifying inside
            // that window reads the pre-restart unit state. Wait past the
            // arm window before probing (the restart-landed gate then
            // proves the landing rather than trusting the moment).
            if matches!(spec.driver, Driver::SelfDriver) {
                std::thread::sleep(std::time::Duration::from_secs(
                    factory_deploy::selfdrv::RESTART_ARM_SECONDS + 3,
                ));
            }
            let verdict = verify_deploy(runner.as_ref(), &spec);
            verdict.to_json_stdout();
            verdict.print_summary_stderr();
            std::process::exit(verdict.exit_code());
        }
    }
    std::process::exit(0)
}

/// `pick` without the env knob: flag, else first existing candidate.
fn pick_option_exists(
    explicit: Option<PathBuf>,
    env_var: &str,
    candidates: &[&str],
) -> Option<PathBuf> {
    let p = pick(explicit, env_var, candidates);
    p.exists().then_some(p)
}

fn home_join(rel: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    format!("{home}/{rel}")
}

fn main() {
    let cli = Cli::parse();
    match cli.cmd {
        Command::Run {
            prompt,
            repo,
            config,
            token_file,
            deploy_key,
            known_hosts,
            prompts_dir,
            traces_dir,
        } => cmd_run(
            &prompt,
            &repo,
            config,
            token_file,
            deploy_key,
            known_hosts,
            prompts_dir,
            traces_dir,
            cli.db,
        ),
        Command::Approve { task } => cmd_approve(cli.db, task, &mut io::stdout()),
        Command::Answer { task, text } => cmd_answer(cli.db, task, text),
        Command::Escalate { task, abandon } => cmd_escalate(cli.db, task, abandon),
        Command::Ack { task } => cmd_ack(cli.db, task),
        Command::OpenPr { task } => cmd_open_pr(cli.db, task),
        Command::MergeConfirm { task } => cmd_merge_confirm(cli.db, task),
        Command::Finding { id, verdict } => {
            let FindingVerdict::FalsePositive = verdict;
            cmd_finding(cli.db, id)
        }
        Command::Status => cmd_status(cli.db, &mut io::stdout()),
        Command::Readiness { check, config } => {
            let code = cmd_readiness(check, config, &mut io::stdout());
            let _ = io::stdout().flush();
            std::process::exit(code);
        }
        Command::Tui => cmd_tui(cli.db),
        Command::Export {
            dataset: ExportDataset::Laya { out },
        } => cmd_export(cli.db, out),
        Command::Stop { force } => cmd_stop(cli.db, force),
        Command::Takeover { task } => cmd_takeover(cli.db, task),
        Command::Resume { task } => cmd_resume(cli.db, task),
        Command::Cancel { task } => cmd_cancel(cli.db, task),
        Command::Followups => cmd_followups(cli.db, &mut io::stdout()),
        Command::Followup { task, config } => cmd_followup(cli.db, task, config, &mut io::stdout()),
        Command::Cleanup { build_cache } => cmd_cleanup(cli.db, build_cache),
        Command::Daemon => cmd_daemon(cli.db),
        Command::Foreman { action } => cmd_foreman(cli.db, action),
        Command::Ask { question, task } => cmd_ask(cli.db, question, task),
        Command::Web {
            port,
            config,
            prompts_dir,
            checkout,
        } => cmd_web(cli.db, port, config, prompts_dir, checkout),
        Command::DiscordBridge { config } => cmd_discord_bridge(cli.db, config),
        Command::Deploy {
            repo,
            config,
            stage,
        } => cmd_deploy(&repo, config, stage),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Process-wide serialization for tests that mutate the environment
    /// (M4-review nit 22): `set_var`/`remove_var` touch process-global
    /// state, so tests sharing a knob (FACTORY_CONFIG,
    /// FACTORY_LLM_API_BASE, the knob probes) raced under the default
    /// parallel harness — one test's `remove_var` deleted another's
    /// `set_var` mid-assertion. Poisoned lock = a holder panicked
    /// mid-mutation; every holder sets what it needs first, so proceed.
    static ENV_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn pick_prefers_flag_then_env_then_existing_then_default() {
        let _env = env_guard();
        let flag = pick(
            Some(PathBuf::from("/flag/path")),
            "FACTORY_TEST_KNOB_UNUSED",
            &["/a", "/b"],
        );
        assert_eq!(flag, PathBuf::from("/flag/path"));
        // The last candidate is the stated default even when nothing exists.
        let none = pick(
            None,
            "FACTORY_TEST_KNOB_UNUSED",
            &["/nonexistent-a/factory", "/nonexistent-b/factory"],
        );
        assert_eq!(none, PathBuf::from("/nonexistent-b/factory"));
        // An existing candidate wins over the default.
        let here = pick(
            None,
            "FACTORY_TEST_KNOB_UNUSED",
            &["Cargo.toml", "/nonexistent/factory"],
        );
        assert_eq!(here, PathBuf::from("Cargo.toml"));
        std::env::set_var("FACTORY_TEST_KNOB_SET", "/env/path");
        let env = pick(None, "FACTORY_TEST_KNOB_SET", &["Cargo.toml"]);
        assert_eq!(env, PathBuf::from("/env/path"));
        std::env::remove_var("FACTORY_TEST_KNOB_SET");
    }

    #[test]
    fn cli_grammar_accepts_run_with_all_knobs() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        let cli = <Cli as clap::Parser>::try_parse_from([
            "factory",
            "--db",
            "/db.sqlite3",
            "run",
            "add a field",
            "--repo",
            "discordmod",
            "--config",
            "/c.toml",
            "--token-file",
            "/t",
            "--deploy-key",
            "/k",
            "--known-hosts",
            "/kh",
            "--prompts-dir",
            "/p",
            "--traces-dir",
            "/tr",
        ])
        .expect("parses");
        assert_eq!(cli.db, Some(PathBuf::from("/db.sqlite3")));
        match cli.cmd {
            Command::Run {
                prompt,
                repo,
                config,
                ..
            } => {
                assert_eq!(prompt, "add a field");
                assert_eq!(repo, "discordmod");
                assert_eq!(config, Some(PathBuf::from("/c.toml")));
            }
            other => {
                let _ = other;
                panic!("wrong subcommand")
            }
        }
        // Bare run still parses (all knobs optional).
        assert!(
            <Cli as clap::Parser>::try_parse_from(["factory", "run", "x", "--repo", "r"]).is_ok()
        );
    }

    #[test]
    fn db_flag_works_before_and_after_subcommands() {
        let before =
            <Cli as clap::Parser>::try_parse_from(["factory", "--db", "/before.sqlite3", "status"])
                .expect("parses");
        assert_eq!(before.db, Some(PathBuf::from("/before.sqlite3")));
        let after =
            <Cli as clap::Parser>::try_parse_from(["factory", "daemon", "--db", "/after.sqlite3"])
                .expect("parses");
        assert_eq!(after.db, Some(PathBuf::from("/after.sqlite3")));
        assert!(matches!(after.cmd, Command::Daemon));
        // Default: no flag means the knob ladder (env/candidates) decides.
        let none = <Cli as clap::Parser>::try_parse_from(["factory", "stop"]).expect("parses");
        assert_eq!(none.db, None);
    }

    /// The `foreman` grammar (15A §3.4): bare runs the loop, the three
    /// operator verbs parse under it.
    #[test]
    fn cli_grammar_accepts_foreman_and_verbs() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        let bare = <Cli as clap::Parser>::try_parse_from(["factory", "foreman"]).expect("parses");
        assert!(matches!(bare.cmd, Command::Foreman { action: None }));
        let status = <Cli as clap::Parser>::try_parse_from(["factory", "foreman", "status"])
            .expect("status parses");
        assert!(matches!(
            status.cmd,
            Command::Foreman {
                action: Some(ForemanAction::Status)
            }
        ));
        let pause = <Cli as clap::Parser>::try_parse_from(["factory", "foreman", "pause"])
            .expect("pause parses");
        assert!(matches!(
            pause.cmd,
            Command::Foreman {
                action: Some(ForemanAction::Pause)
            }
        ));
        let resume = <Cli as clap::Parser>::try_parse_from(["factory", "foreman", "resume"])
            .expect("resume parses");
        assert!(matches!(
            resume.cmd,
            Command::Foreman {
                action: Some(ForemanAction::Resume)
            }
        ));
    }

    /// The `ask` grammar (15A §7): the question is a required positional;
    /// `--task` scopes it to one task.
    #[test]
    fn cli_grammar_accepts_ask_with_optional_task() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        let bare =
            <Cli as clap::Parser>::try_parse_from(["factory", "ask", "why is task 65 parked?"])
                .expect("parses");
        match bare.cmd {
            Command::Ask { question, task } => {
                assert_eq!(question, "why is task 65 parked?");
                assert_eq!(task, None);
            }
            other => {
                let _ = other;
                panic!("wrong subcommand")
            }
        }
        let scoped = <Cli as clap::Parser>::try_parse_from(["factory", "ask", "q", "--task", "65"])
            .expect("parses");
        match scoped.cmd {
            Command::Ask { question, task } => {
                assert_eq!(question, "q");
                assert_eq!(task, Some(65));
            }
            other => {
                let _ = other;
                panic!("wrong subcommand")
            }
        }
        // The question is required.
        assert!(<Cli as clap::Parser>::try_parse_from(["factory", "ask"]).is_err());
    }

    /// `factory ask` (15A §7): the record step writes the pinned CLI row
    /// (actor `cli:<$USER>`, surface `cli`, empty ctx, pending); the poll
    /// loop returns a seeded answer immediately and an unanswered question
    /// id times out at once with `None`; the printed block carries the
    /// answer text + the attribution tail. Seeding the answer uses the
    /// store's own `foreman_answer_question` (answer row + status flip in
    /// one call — exactly the foreman's write).
    #[test]
    fn ask_records_cli_row_and_poll_returns_answer_or_timeout() {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "factory-cli-ask-test-{}-{n}.sqlite3",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&path);
        let _env = env_guard();
        let old_user = std::env::var("USER").ok();
        std::env::set_var("USER", "asktest");
        let qid;
        {
            let store = Store::open(&path).expect("open temp store");
            // Record half: the CLI question row (task-scoped).
            qid = record_ask(&store, "why is task 65 parked?", Some(65)).expect("record");
            let pending = store.foreman_pending_questions(10).expect("pending");
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].id, qid);
            assert_eq!(pending[0].actor, "cli:asktest");
            assert_eq!(pending[0].surface, "cli");
            assert_eq!(pending[0].task_id, Some(65));
            assert_eq!(pending[0].text, "why is task 65 parked?");
            assert_eq!(pending[0].ctx, "");
            assert_eq!(pending[0].status, "pending");
            // The foreman's write: answer row + status flip in one call.
            store
                .foreman_answer_question(qid, "task 65 is parked on the results gate", "foreman")
                .expect("answer");
        }
        let answer;
        {
            let store = Store::open(&path).expect("reopen");
            // Seeded answer: immediate (1 s budget, 0 s poll).
            answer = poll_answer(&store, qid, 1, 0)
                .expect("poll")
                .expect("answer present");
            assert_eq!(answer.question_id, qid);
            assert_eq!(answer.text, "task 65 is parked on the results gate");
            assert_eq!(answer.source, "foreman");
            // An unanswered question id: (0, 0) times out at once.
            assert!(poll_answer(&store, qid + 9999, 0, 0)
                .expect("poll")
                .is_none());
        }
        // The printed shape: answer text + the attribution tail.
        let mut buf: Vec<u8> = Vec::new();
        print_answer(&answer, 3, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains("task 65 is parked on the results gate"),
            "{text}"
        );
        assert!(text.contains("— answered by foreman, question #"), "{text}");
        assert!(text.contains("(3s)"), "{text}");
        match old_user {
            Some(u) => std::env::set_var("USER", u),
            None => std::env::remove_var("USER"),
        }
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// The pause/resume verbs flip the persisted control flag (15A §3.4)
    /// and `status` renders the full block against a seeded store.
    #[test]
    fn foreman_verbs_flip_control_and_status_renders() {
        use factory_core::event::TaskEvent;
        use factory_core::tier::RiskTier;
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "factory-cli-foreman-test-{}-{n}.sqlite3",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&path);
        let db = Some(path.clone());
        {
            let store = Store::open(&path).expect("open temp store");
            // Seed: one Escalated task with its escalation row + one open episode.
            let id = store.create_task("ship it", "discordmod").expect("create");
            let steps: Vec<TaskEvent> = vec![
                TaskEvent::PlanningStarted {
                    run_id: "p1".into(),
                },
                TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h1".into(),
                    tier: RiskTier::Tier2,
                },
                TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                TaskEvent::Escalated {
                    reason: factory_core::event::EscalationReason::ResultsGate,
                },
            ];
            for (i, ev) in steps.iter().enumerate() {
                assert!(store.record(id, ev, &format!("seed-{i}")).expect("record"));
            }
            store
                .write_escalation(id, "results_gate", "spend cap")
                .expect("escalation row");
            assert_eq!(
                factory_foreman::watcher::sweep_parked(&store).expect("sweep"),
                1
            );
            store
                .foreman_open_episode("cluster-x", "git provisioning cluster", &[id])
                .expect("episode");
        }
        cmd_foreman_pause(db.clone(), true);
        {
            let store = Store::open(&path).expect("reopen");
            assert_eq!(
                store
                    .foreman_get_control("paused")
                    .expect("control")
                    .as_deref(),
                Some("1")
            );
            assert!(factory_foreman::watcher::is_paused(&store).expect("paused"));
        }
        cmd_foreman_pause(db.clone(), false);
        {
            let store = Store::open(&path).expect("reopen");
            assert_eq!(
                store
                    .foreman_get_control("paused")
                    .expect("control")
                    .as_deref(),
                Some("0")
            );
        }
        let mut buf: Vec<u8> = Vec::new();
        cmd_foreman_status(db, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        for needle in [
            "heartbeat:",
            "paused: no",
            "observations (24h): 1",
            "escalated:results_gate",
            "episodes (open): 1",
            "cluster-x",
            "diagnosis budget",
        ] {
            assert!(text.contains(needle), "status lacks {needle:?}: {text}");
        }
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// M3 gate-renderer regression: the required-reviewer set is tier-aware
    /// (8A §6). A Tier1 head whose single required reviewer — the first
    /// roster entry — approved must render `merge_ready`; the old hand-rolled
    /// `&=` fold seeded `false` printed `waiting: reviewers_approved_head`
    /// for exactly this head (`false & true == false`). A Tier2 head with the
    /// same seed but no verdict from the second required reviewer must render
    /// `waiting: reviewers_approved_head`.
    #[test]
    fn tier1_merge_ready_and_tier2_reviewer_gate() {
        use factory_core::repo::GitHubRepo;
        use factory_store::CheckObservation;
        use std::sync::atomic::{AtomicU64, Ordering};

        // Unique temp path: same convention as the worker/store tests.
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "factory-cli-gate-test-{}-{n}.sqlite3",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("open temp store");

        let cfg = RepoConfig {
            name: "gate-repo".into(),
            github: GitHubRepo {
                owner: "tester".into(),
                repo: "GateRepo".into(),
            },
            checkout: "/repos/GateRepo".into(),
            base_branch: "master".into(),
            runner_image: "factory-runner-rust:local".into(),
            cargo: true,
            checks: vec!["cargo test --workspace".into()],
            protected_paths: vec![],
            env_allowlist: vec!["PATH".into()],
            worktrees_root: "/worktrees".into(),
            required_checks: vec!["fmt".into(), "clippy".into(), "test".into()],
            ci_repro: vec![],
            reviewers: vec!["correctness".into(), "security".into()],
            // M4 required keys (11A §2): explicit lists, an absent key is
            // a registry typo, not a silent empty policy.
            registries: vec!["crates.io".into()],
            egress_allow: vec![],
            secrets: vec!["GATE_REPO_TOKEN".into()],
            deploy_key: None,
            is_factory: false,
            outcome_watch_days: None,
            verification_overhead_ratio_max: None,
            drift_warn_threshold: None,
            spot_audit_every: None,
            deploy: None,
            models: None,
            modulation: None,
        };
        let repos = [cfg.clone()];
        let sha = "0123456789abcdef0123456789abcdef01234567";

        let id = store.create_task("gate probe", &cfg.name).unwrap();
        // GREEN rollup: every required check observed completed+success
        // (same seeding as the store's ci_rollup test), so the rollup is
        // Some and green and the readiness block is reached.
        let green: Vec<CheckObservation> = cfg
            .required_checks
            .iter()
            .map(|name| CheckObservation {
                name: name.clone(),
                status: "completed".into(),
                conclusion: Some("success".into()),
                details_url: None,
            })
            .collect();
        store.record_check_states(id, sha, &green).unwrap();
        // Only the FIRST roster reviewer has a verdict on this head; the
        // second reviewer's verdict is absent (missing != approved).
        store
            .record_verdict(id, "run-1", &cfg.reviewers[0], sha, true)
            .unwrap();

        // AwaitingMerge is past plan approval (plan_ok); no findings/acks
        // rows exist, so both blocking counters are 0. row.repo matches
        // find(repos, &row.repo).
        let row = |tier: &str| TaskRow {
            id,
            repo: cfg.name.clone(),
            state: TaskState::AwaitingMerge,
            pr_url: Some("https://github.com/tester/GateRepo/pull/1".into()),
            tier: Some(tier.into()),
            lease_owner: None,
            lease_expires_at: None,
        };

        let mut buf = Vec::new();
        print_gate(&store, &repos, &row("Tier1"), sha, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("merge_ready"), "tier1 render: {text}");
        assert!(!text.contains("waiting"), "tier1 render: {text}");

        let mut buf = Vec::new();
        print_gate(&store, &repos, &row("Tier2"), sha, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("waiting"), "tier2 render: {text}");
        assert!(
            text.contains("reviewers_approved_head"),
            "tier2 render: {text}"
        );

        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn print_gate_renders_criterion_summary_when_rows_exist() {
        use factory_core::repo::GitHubRepo;
        use std::sync::atomic::{AtomicU64, Ordering};

        // Unique temp path: same convention as the gate-render test above.
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "factory-cli-criterion-test-{}-{n}.sqlite3",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("open temp store");

        let cfg = RepoConfig {
            name: "criterion-repo".into(),
            github: GitHubRepo {
                owner: "tester".into(),
                repo: "CriterionRepo".into(),
            },
            checkout: "/repos/CriterionRepo".into(),
            base_branch: "master".into(),
            runner_image: "factory-runner-rust:local".into(),
            cargo: true,
            checks: vec!["cargo test --workspace".into()],
            protected_paths: vec![],
            env_allowlist: vec!["PATH".into()],
            worktrees_root: "/worktrees".into(),
            required_checks: vec![],
            ci_repro: vec![],
            reviewers: vec!["correctness".into()],
            registries: vec!["crates.io".into()],
            egress_allow: vec![],
            secrets: vec![],
            deploy_key: None,
            is_factory: false,
            outcome_watch_days: None,
            verification_overhead_ratio_max: None,
            drift_warn_threshold: None,
            spot_audit_every: None,
            deploy: None,
            models: None,
            modulation: None,
        };
        let repos = [cfg.clone()];
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        let id = store.create_task("criterion probe", &cfg.name).unwrap();
        let row = TaskRow {
            id,
            repo: cfg.name.clone(),
            state: TaskState::AwaitingMerge,
            pr_url: None,
            tier: Some("Tier1".into()),
            lease_owner: None,
            lease_expires_at: None,
        };

        // No rows ⇒ no criterion line at all (existing output untouched).
        let mut buf = Vec::new();
        print_gate(&store, &repos, &row, sha, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(!text.contains("criterion checks"), "{text}");

        // One pass + one fail ⇒ the summary line plus one line per
        // non-passing criterion; passing rows get no detail line.
        store
            .record_criterion_check(
                id,
                sha,
                &factory_store::CriterionResult {
                    criterion: "cargo test green".into(),
                    command: "cargo test --workspace".into(),
                    status: "pass".into(),
                    exit_code: Some(0),
                    output_tail: String::new(),
                    ran_at: "t".into(),
                },
            )
            .unwrap();
        store
            .record_criterion_check(
                id,
                sha,
                &factory_store::CriterionResult {
                    criterion: "grep finds the marker".into(),
                    command: "grep -r marker src".into(),
                    status: "fail".into(),
                    exit_code: Some(1),
                    output_tail: "no match".into(),
                    ran_at: "t".into(),
                },
            )
            .unwrap();
        let mut buf = Vec::new();
        print_gate(&store, &repos, &row, sha, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("criterion checks: 1/2 passed"), "{text}");
        assert!(
            text.contains("criterion `grep finds the marker`: fail (exit 1)"),
            "{text}"
        );
        assert!(
            !text.contains("criterion `cargo test green`"),
            "passing rows get no detail line: {text}"
        );

        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn takeover_and_resume_parse_task_numbers() {
        let t =
            <Cli as clap::Parser>::try_parse_from(["factory", "takeover", "42"]).expect("parses");
        assert!(matches!(t.cmd, Command::Takeover { task: 42 }));
        let r =
            <Cli as clap::Parser>::try_parse_from(["factory", "--db", "/x.sqlite3", "resume", "7"])
                .expect("parses");
        assert!(matches!(r.cmd, Command::Resume { task: 7 }));
        assert_eq!(r.db, Some(PathBuf::from("/x.sqlite3")));
        // The task number is required on both.
        assert!(<Cli as clap::Parser>::try_parse_from(["factory", "takeover"]).is_err());
        assert!(<Cli as clap::Parser>::try_parse_from(["factory", "resume"]).is_err());
        // `cancel` parses like its siblings: one required task number.
        let c =
            <Cli as clap::Parser>::try_parse_from(["factory", "--db", "/y.sqlite3", "cancel", "2"])
                .expect("parses");
        assert!(matches!(c.cmd, Command::Cancel { task: 2 }));
        assert_eq!(c.db, Some(PathBuf::from("/y.sqlite3")));
        assert!(<Cli as clap::Parser>::try_parse_from(["factory", "cancel"]).is_err());
    }

    #[test]
    fn cleanup_parses_with_optional_build_cache() {
        let bare = <Cli as clap::Parser>::try_parse_from(["factory", "cleanup"]).expect("parses");
        assert!(matches!(bare.cmd, Command::Cleanup { build_cache: false }));
        let flagged =
            <Cli as clap::Parser>::try_parse_from(["factory", "cleanup", "--build-cache"])
                .expect("parses");
        assert!(matches!(
            flagged.cmd,
            Command::Cleanup { build_cache: true }
        ));
    }

    /// The `cmd_run` self-modification refusal, composed from the same
    /// two reads the command does (one registry text → `parse_registry` +
    /// `load_settings`): the factory's own entry refuses while
    /// `[settings] self_modification = false`, and a missing/malformed
    /// table reads as closed, never as permission (11A §2/§7).
    #[test]
    fn settings_gate_refuses_factory_entry_in_cmd_run() {
        let text = r#"
[[repos]]
name = "factory"
github = { owner = "tester", repo = "Factory" }
checkout = "/src/Factory"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["make test"]
protected_paths = ["Makefile"]
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = []
reviewers = ["correctness"]
registries = []
egress_allow = []
secrets = []
is_factory = true
"#;
        let repos = parse_registry(text).expect("registry parses");
        let cfg = find(&repos, "factory").expect("factory entry present");
        // No `[settings]` table at all: every gate closed.
        let closed = load_settings(text);
        assert!(!closed.self_modification, "absence is never permission");
        let reason = schedulable(&closed, cfg).expect_err("factory entry + closed gate refuses");
        assert!(reason.contains("self-modification gate"), "{reason}");
        // A human raising the flag opens exactly this gate (11A §2).
        let open = load_settings(&format!("{text}[settings]\nself_modification = true\n"));
        assert_eq!(schedulable(&open, cfg), Ok(()));
        // Any non-factory entry schedules with the flag down.
        let mut plain = cfg.clone();
        plain.is_factory = false;
        plain.name = "somewhere-else".into();
        assert_eq!(schedulable(&closed, &plain), Ok(()));
    }

    /// The takeover/resume command surface's store semantics: the pinned
    /// task-scoped dedup keys, park + restore through the transactional
    /// apply, and rejection (nothing written) from a state with nothing to
    /// take over (12A §9). `die` exits the process, so the illegal cases
    /// are asserted at the `record` call the commands make, not by
    /// invoking the command functions.
    #[test]
    fn takeover_parks_resume_hands_back_pinned_keys_reject_illegal() {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "factory-cli-takeover-test-{}-{n}.sqlite3",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("open temp store");
        let id = store.create_task("takeover probe", "gate-repo").unwrap();
        // `Received` has no agent activity to freeze: a rejected
        // transition, and the event row was rolled back with it.
        let err = store
            .record(id, &TaskEvent::HumanTakeover, &format!("takeover:{id}"))
            .unwrap_err();
        assert!(matches!(err, StoreError::Transition(_)), "{err}");
        assert_eq!(
            store.replay(id).map(|l| l.len()).unwrap(),
            1,
            "rejected takeover wrote nothing"
        );
        // Park the running planner, then the commands' exact appends:
        // first records, the pinned key dedups the second, resume restores.
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                "walk:plan",
            )
            .unwrap();
        assert!(store
            .record(id, &TaskEvent::HumanTakeover, &format!("takeover:{id}"))
            .unwrap());
        assert!(
            !store
                .record(id, &TaskEvent::HumanTakeover, &format!("takeover:{id}"))
                .unwrap(),
            "task-pinned key dedups a double takeover"
        );
        assert_eq!(store.project(id).unwrap().state, TaskState::HumanTakeover);
        assert!(store
            .record(id, &TaskEvent::AgentResume, &format!("resume:{id}"))
            .unwrap());
        assert_eq!(store.project(id).unwrap().state, TaskState::Planning);
        // Resume without a takeover has no origin to restore: refused.
        let id2 = store.create_task("never taken over", "gate-repo").unwrap();
        store
            .record(
                id2,
                &TaskEvent::PlanningStarted {
                    run_id: "r2".into(),
                },
                "walk:plan2",
            )
            .unwrap();
        let err2 = store
            .record(id2, &TaskEvent::AgentResume, &format!("resume:{id2}"))
            .unwrap_err();
        assert!(matches!(err2, StoreError::Transition(_)), "{err2}");
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// The `factory open-pr` surface's store semantics (15A §5.2): the
    /// pinned confirm append on an Escalated row (double-confirm dedup,
    /// return to the frozen origin), and the refusal from a non-Escalated
    /// row. `die` exits the process, so the illegal case is asserted at
    /// the `record` call the commands make (the takeover test's
    /// discipline).
    #[test]
    fn open_pr_parses_and_confirms_an_escalated_row_only() {
        // Parse: `factory open-pr 65` — one required task number.
        let p =
            <Cli as clap::Parser>::try_parse_from(["factory", "open-pr", "65"]).expect("parses");
        assert!(matches!(p.cmd, Command::OpenPr { task: 65 }));
        assert!(<Cli as clap::Parser>::try_parse_from(["factory", "open-pr"]).is_err());

        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "factory-cli-openpr-test-{}-{n}.sqlite3",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("open temp store");
        // Walk to the ResultsGate park: plan → approve → implement → park.
        let id = store.create_task("confirmed push", "r").unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "r1".into(),
                },
                &format!("planning:{id}"),
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "h1".into(),
                    tier: factory_core::tier::RiskTier::Tier2,
                },
                &format!("plan_generated:{id}:1"),
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::PlanApproved {
                    plan_version_id: 1,
                    actor: "human".into(),
                },
                &format!("plan_approved:{id}:1"),
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::ImplementationStarted {
                    run_id: "r2".into(),
                },
                &format!("impl:r2:{id}"),
            )
            .unwrap();
        store
            .record(
                id,
                &TaskEvent::Escalated {
                    reason: factory_core::event::EscalationReason::ResultsGate,
                },
                &format!("results_gate:{id}:1"),
            )
            .unwrap();
        assert_eq!(store.project(id).unwrap().state, TaskState::Escalated);
        // The command's exact append: recorded, returns to the frozen
        // origin (the daemon's confirm path drives it from there).
        let dedup = format!("open_pr:{id}:2026-12-18T00:00:00Z");
        assert!(store
            .record(
                id,
                &TaskEvent::PrOpenConfirmed {
                    actor: "cli:tester".into()
                },
                &dedup
            )
            .unwrap());
        assert_eq!(store.project(id).unwrap().state, TaskState::Implementing);
        // The pinned key dedups a double confirm.
        assert!(!store
            .record(
                id,
                &TaskEvent::PrOpenConfirmed {
                    actor: "cli:tester".into()
                },
                &dedup
            )
            .unwrap());
        // A non-Escalated row refuses — the command's ANOMALY-die shape.
        let id2 = store.create_task("not parked", "r").unwrap();
        let err = store
            .record(
                id2,
                &TaskEvent::PrOpenConfirmed {
                    actor: "cli:tester".into(),
                },
                &format!("open_pr:{id2}:x"),
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::Transition(_)), "{err}");
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn merge_confirm_parses_and_records_the_human_act() {
        let p = <Cli as clap::Parser>::try_parse_from(["factory", "merge-confirm", "65"])
            .expect("merge-confirm parses");
        assert!(matches!(p.cmd, Command::MergeConfirm { task: 65 }));
        assert!(<Cli as clap::Parser>::try_parse_from(["factory", "merge-confirm"]).is_err());

        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "factory-cli-merge-confirm-test-{}-{n}.sqlite3",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("open temp store");
        let id = store.create_task("confirmed merge", "r").unwrap();
        let head = "a".repeat(40);
        let events = [
            TaskEvent::PlanningStarted {
                run_id: "p1".into(),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: "h1".into(),
                tier: factory_core::tier::RiskTier::Tier2,
            },
            TaskEvent::PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            TaskEvent::ImplementationStarted {
                run_id: "i1".into(),
            },
            TaskEvent::PrCreated {
                pr_number: 7,
                head_sha: head.clone(),
            },
            TaskEvent::Escalated {
                reason: factory_core::event::EscalationReason::FactoryMergeGuard,
            },
        ];
        for (i, event) in events.iter().enumerate() {
            store
                .record(id, event, &format!("merge-confirm-seed-{i}"))
                .unwrap();
        }
        assert_eq!(merge_confirm_gates(&store, id).expect("gates"), (7, head));
        cmd_merge_confirm(Some(path.clone()), id);
        assert_eq!(store.project(id).unwrap().state, TaskState::AwaitingMerge);
        let confirmation = store
            .replay(id)
            .unwrap()
            .into_iter()
            .find(|r| matches!(r.event, TaskEvent::PrMergedConfirmed { .. }))
            .expect("merge confirmation recorded");
        assert!(confirmation
            .dedup_key
            .starts_with(&format!("merge_confirm:{id}:")));
        assert!(matches!(
            &confirmation.event,
            TaskEvent::PrMergedConfirmed { actor } if actor.starts_with("cli:")
        ));

        // Both refusals happen before the append and leave the replay untouched.
        let headless = store.create_task("headless", "r").unwrap();
        let before = store.replay(headless).unwrap().len();
        let err = merge_confirm_gates(&store, headless).unwrap_err();
        assert!(err.contains("no recorded PR head"), "{err}");
        assert_eq!(store.replay(headless).unwrap().len(), before);

        let terminal = store.create_task("terminal", "r").unwrap();
        store
            .record(terminal, &TaskEvent::CancelRequested, "cancel:terminal")
            .unwrap();
        let before = store.replay(terminal).unwrap().len();
        let err = merge_confirm_gates(&store, terminal).unwrap_err();
        assert!(err.contains("row is terminal"), "{err}");
        assert_eq!(store.replay(terminal).unwrap().len(), before);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn cancel_reap_uses_the_registry_entry_and_is_idempotent() {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "factory-cli-reap-test-{}-{n}.sqlite3",
            std::process::id(),
        ));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("open temp store");
        let id = store.create_task("cancel probe", "reaprepo").unwrap();

        // The reaping assertion needs a real git (`remove_worktree` spawns
        // it); CI's test container (recheck.yml runs rust:1-slim-bookworm,
        // which ships none) skips it — the local gate (`make test`) and the
        // factory-git suite exercise the same mechanics end to end. The
        // git-free paths (no worktree, unknown repo) always assert.
        let has_git = std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok();

        // A plain directory standing at the deterministic task-worktree path.
        let root =
            std::env::temp_dir().join(format!("factory-cli-reap-root-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        if has_git {
            factory_git::git_workdir(&repo, &["init", "--initial-branch=master"]).unwrap();
        }
        let wt_root = root.join("worktrees");
        let wt = worktree_path(&wt_root.to_string_lossy(), "reaprepo", id);
        std::fs::create_dir_all(&wt).unwrap();

        let toml = format!(
            r#"
[[repos]]
name = "reaprepo"
github = {{ owner = "tester", repo = "ReapRepo" }}
checkout = "{}"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["cargo test --workspace"]
protected_paths = []
env_allowlist = ["PATH"]
worktrees_root = "{}"
required_checks = []
reviewers = ["correctness"]
registries = ["crates.io"]
egress_allow = []
secrets = []
"#,
            repo.display(),
            wt_root.display()
        );
        let repos = parse_registry(&toml).expect("fixture registry parses");
        if has_git {
            reap_worktree(&store, id, &repos);
            assert!(!wt.exists(), "worktree reaped");
            // Idempotent: a second pass finds nothing and changes nothing.
            reap_worktree(&store, id, &repos);
        } else {
            println!("cancel_reap: no git on PATH — reaping assertion skipped");
        }
        // Unknown repo: skip honestly, never panic. (git-free)
        let id2 = store.create_task("unknown repo", "nowhere").unwrap();
        reap_worktree(&store, id2, &repos);
        // Known repo, no worktree on disk: no-op. (git-free)
        let id3 = store.create_task("no worktree", "reaprepo").unwrap();
        reap_worktree(&store, id3, &repos);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The registry fixture for the status-preview tests (11A §2 explicit
    /// keys, same shape `settings_gate...` parses): one source of truth,
    /// consumed as a struct by the `effective_spec` assertions and as TOML
    /// — via `FACTORY_CONFIG` — by the `cmd_status` end-to-end.
    const SPEC_REPO_TOML: &str = r#"
[[repos]]
name = "specrepo"
github = { owner = "tester", repo = "SpecRepo" }
checkout = "/src/SpecRepo"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["cargo test --workspace"]
protected_paths = ["Makefile"]
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = []
reviewers = ["correctness", "security"]
registries = ["crates.io"]
egress_allow = []
secrets = ["SPEC_REPO_TOKEN"]
"#;

    fn spec_repo_cfg() -> RepoConfig {
        find(
            &parse_registry(SPEC_REPO_TOML).expect("fixture registry parses"),
            "specrepo",
        )
        .expect("specrepo entry")
        .clone()
    }

    /// The launch shape a projected state dispatches (11A §8): every
    /// plan-pending state previews the planner identity (ro worktree),
    /// Approved/Implementing the implementer identity (task network,
    /// writable worktree + nested checkout mounts, the declared
    /// registries egress), the PR-side states the reviewer identity,
    /// and takeover/terminal states nothing (12A §9). No identity
    /// carries a credential of any kind (2026-12-11 audit).
    #[test]
    fn effective_spec_shapes_follow_the_projected_state() {
        use factory_exec::{EgressDest, EgressSource, NetworkPolicy};
        let cfg = spec_repo_cfg();
        let llm = "192.168.0.126:8088";
        for state in [
            TaskState::Received,
            TaskState::Planning,
            TaskState::AwaitingAnswer,
            TaskState::AwaitingPlanApproval,
        ] {
            let spec = effective_spec(&cfg, Some(llm), 7, state)
                .expect("dispatching state has a launch shape");
            assert!(spec.worktree_readonly, "{state:?} mounts /work read-only");
            assert_eq!(spec.worktree, PathBuf::from("/src/SpecRepo"));
            assert_eq!(spec.container_name, "factory-task7-planner-0");
            // P3.10: the planner identity carries the staged-skills
            // bind (existence/catalog is a live fact the pure preview
            // never sees — the documented honest-preview caveat).
            assert!(
                spec.mounts.iter().any(|m| m.skills
                    && m.read_only
                    && m.container == std::path::Path::new("/skills")),
                "{state:?} planner identity carries the staged skills bind: {:?}",
                spec.mounts
            );
            assert_eq!(
                spec.egress,
                vec![EgressDest {
                    destination: llm.into(),
                    source: EgressSource::RuntimeLlm,
                }]
            );
        }
        for state in [TaskState::Approved, TaskState::Implementing] {
            let spec = effective_spec(&cfg, Some(llm), 7, state)
                .expect("dispatching state has a launch shape");
            assert_eq!(spec.container_name, "factory-task7-implementer-0");
            assert_eq!(spec.network, NetworkPolicy::GithubOnly, "{state:?}");
            assert!(!spec.worktree_readonly);
            assert_eq!(spec.worktree, PathBuf::from("/worktrees/specrepo/task-7"));
            // Nested checkout mounts, mirroring the real launch: RO base
            // plus the four RW git subtrees, config/hooks stay RO.
            assert!(spec
                .mounts
                .iter()
                .any(|m| m.repo_store && m.read_only && m.host == cfg.checkout));
            for sub in [
                ".git/objects",
                ".git/refs/heads/factory",
                ".git/logs/refs/heads/factory",
                ".git/worktrees/task-7",
            ] {
                assert!(
                    spec.mounts
                        .iter()
                        .any(|m| !m.read_only && m.host.ends_with(sub)),
                    "{sub} RW mount present: {:?}",
                    spec.mounts
                );
            }
            // P3.10: the implementer identity carries the same bind.
            assert!(
                spec.mounts.iter().any(|m| m.skills
                    && m.read_only
                    && m.container == std::path::Path::new("/skills")),
                "{state:?} implementer identity carries the staged skills bind: {:?}",
                spec.mounts
            );
            assert!(spec
                .egress
                .iter()
                .any(|e| e.source == EgressSource::RuntimeLlm));
            assert!(
                spec.egress
                    .iter()
                    .any(|e| e.destination == "crates.io" && e.source == EgressSource::Registry),
                "registry egress mirrors cfg.registries: {:?}",
                spec.egress
            );
            // Unset endpoint = baseline-only, exactly like the real launch.
            let bare = effective_spec(&cfg, None, 7, state).expect("shape");
            assert!(bare
                .egress
                .iter()
                .all(|e| e.source != EgressSource::RuntimeLlm));
        }
        // The reviewer identity for the PR-side states: ro worktree + the
        // ro review-guide mirror, model egress only, no credential.
        let spec =
            effective_spec(&cfg, Some(llm), 7, TaskState::ChecksAndReview).expect("reviewer shape");
        assert!(spec.worktree_readonly);
        assert_eq!(spec.container_name, "factory-task7-correctness-0");
        assert!(spec
            .mounts
            .iter()
            .any(|m| m.container == std::path::Path::new("/review-guide") && m.read_only));
        // Reviewers do NOT opt into the staged set this slice: no
        // /skills bind on the reviewer identity (their channel stays
        // review-guide).
        assert!(
            !spec.mounts.iter().any(|m| m.skills),
            "reviewer identity carries no skills mount: {:?}",
            spec.mounts
        );
        assert_eq!(
            spec.egress,
            vec![factory_exec::EgressDest {
                destination: llm.into(),
                source: factory_exec::EgressSource::RuntimeLlm,
            }],
            "reviewers reach the model, never the registries"
        );
        for state in [
            TaskState::HumanTakeover,
            TaskState::Merged,
            TaskState::Cancelled,
            TaskState::Rejected,
            TaskState::Escalated,
        ] {
            assert!(
                effective_spec(&cfg, Some(llm), 7, state).is_none(),
                "{state:?} dispatches no agents (12A §9)"
            );
        }
    }

    /// The audit line carries no credential field at all (2026-12-11
    /// audit): `TaskSpec` has no token field, so the printed JSON
    /// structurally cannot leak a secret value — the strongest form of
    /// the old "path audited, value never serializes" guarantee.
    #[test]
    fn spec_json_carries_no_credential_field() {
        let spec = effective_spec(&spec_repo_cfg(), None, 7, TaskState::Implementing)
            .expect("implementer shape");
        let json = serde_json::to_string(&spec).expect("TaskSpec serializes");
        assert!(
            !json.contains("token"),
            "no credential field or mount serializes: {json}"
        );
        let value = serde_json::to_value(&spec).expect("to_value");
        assert!(
            value.get("token_file").is_none(),
            "the token_file field is gone from the spec shape"
        );
    }

    /// `factory status` prints the effective launch shape as one compact
    /// `spec:` line for a seeded open task (11A §8): temp-store seeding as
    /// the takeover tests, registry fixture via `FACTORY_CONFIG`. A
    /// `Received` task projects to the planner identity — ro /work, model
    /// egress, no credential.
    #[test]
    fn cmd_status_prints_the_effective_spec_line() {
        let _env = env_guard();
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pid = std::process::id();
        let db_path =
            std::env::temp_dir().join(format!("factory-cli-status-test-{pid}-{n}.sqlite3"));
        let reg_path = std::env::temp_dir().join(format!("factory-cli-status-test-{pid}-{n}.toml"));
        let _ = std::fs::remove_file(&db_path);
        std::fs::write(&reg_path, SPEC_REPO_TOML).expect("write fixture registry");
        std::env::set_var("FACTORY_CONFIG", &reg_path);
        std::env::set_var("FACTORY_LLM_API_BASE", "http://192.168.0.126:8088/v1");
        let store = Store::open(&db_path).expect("open temp store");
        let id = store
            .create_task("status probe", "specrepo")
            .expect("create");
        let mut buf = Vec::new();
        cmd_status(Some(db_path.clone()), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        std::env::remove_var("FACTORY_CONFIG");
        std::env::remove_var("FACTORY_LLM_API_BASE");
        let found = text.lines().find(|l| l.starts_with("    spec: "));
        assert!(
            found.is_some(),
            "spec line missing from status render: {text}"
        );
        let line = found.expect("present");
        assert!(
            line.contains("    spec: {\""),
            "compact one-line JSON: {line}"
        );
        assert!(
            line.contains(&format!(r#""container_name":"factory-task{id}-planner-0""#)),
            "{line}"
        );
        assert!(line.contains("\"worktree_readonly\":true"), "{line}");
        assert!(
            line.contains("192.168.0.126:8088"),
            "the model endpoint is audited: {line}"
        );
        assert!(
            !line.contains("token"),
            "no credential field on any launch shape: {line}"
        );
        // The M5 outcome aggregate under the table: nothing merged or
        // regressed in this store, and the fixture registry omits the
        // `outcome_watch_days` knob — the core getter answers the default.
        // Gap 4: the line now names the auto follow-up actuator too.
        assert!(
            text.contains("outcome: 0/0 merged tasks regressed (watched 7d; each regression auto-creates one prioritized follow-up task per source and carries an outcome_regression packet")
                && text.contains("the manual proposal handle stays `factory followups` / `factory followup <task>`"),
            "outcome aggregate line missing: {text}"
        );
        // The A2 drift aggregate under the table: one task, nothing
        // drifted (the honest `0/t` row). The task has no projected tier,
        // so no A8 overhead line renders.
        assert!(
            text.contains(
                "drift: 0/1 tasks in specrepo drifted (planner lever: approve tightens scope)"
            ),
            "drift aggregate line missing: {text}"
        );
        assert!(
            !text.contains("overhead: tier"),
            "a tierless task renders no overhead line: {text}"
        );
        let _ = std::fs::remove_file(&reg_path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
    }

    /// Seed one status-probe task: the legal chain to `Implementing`
    /// (`PlanGenerated` projects the tier), optional scope drift, and per
    /// `(role, tokens)` a run — `None` tokens leaves it unfinished (NULL
    /// usage, A8 counts it zero). Dedup keys carry the task id
    /// (`dedup_key` is globally unique); run ids per role occurrence.
    fn seed_status_probe(
        store: &Store,
        id: u64,
        tier: factory_core::tier::RiskTier,
        drift: bool,
        runs: &[(&str, Option<i64>)],
    ) {
        let steps: Vec<TaskEvent> = vec![
            TaskEvent::PlanningStarted {
                run_id: format!("p{id}"),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: format!("h{id}"),
                tier,
            },
            TaskEvent::PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            TaskEvent::WorktreeCreated {
                path: format!("/w{id}"),
            },
            TaskEvent::ImplementationStarted {
                run_id: format!("i{id}"),
            },
        ];
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store.record(id, ev, &format!("probe-{id}-{i}")).unwrap(),
                "step {i}"
            );
        }
        if drift {
            store
                .record(
                    id,
                    &TaskEvent::ScopeDriftDetected {
                        paths: vec![format!("src/outside{id}.rs")],
                    },
                    &format!("probe-{id}-drift"),
                )
                .unwrap();
        }
        for (n, (role, tokens)) in runs.iter().enumerate() {
            let run_id = format!("factory-task{id}-{role}-{n}");
            store
                .start_run(id, &run_id, (n + 1) as u64, role)
                .expect("start run");
            if let Some(t) = tokens {
                store
                    .finish_run(
                        &run_id,
                        factory_store::RunStatusName::Completed,
                        None,
                        None,
                        Some(*t),
                        None,
                    )
                    .expect("finish run");
            }
        }
    }

    /// `factory status` renders the A2 drift line and the A8 overhead
    /// lines with the algedonic alert: a drifted Tier 2 task whose
    /// review-heavy runs blow the default 3.0 ceiling (900/200 = ratio
    /// 4.5 ⇒ `OVERHEAD-ALERT`), a clean Tier 3 task under it (1.0 ⇒ a
    /// quiet line), and an unfinished run contributing zero tokens. Both
    /// lines name their actuator (`approve`, `config/repos.toml`) per the
    /// M5 §4 render rule.
    #[test]
    fn cmd_status_prints_drift_and_overhead_lines() {
        use factory_core::tier::RiskTier;
        let _env = env_guard();
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pid = std::process::id();
        let db_path =
            std::env::temp_dir().join(format!("factory-cli-overhead-test-{pid}-{n}.sqlite3"));
        let reg_path =
            std::env::temp_dir().join(format!("factory-cli-overhead-test-{pid}-{n}.toml"));
        let _ = std::fs::remove_file(&db_path);
        std::fs::write(&reg_path, SPEC_REPO_TOML).expect("write fixture registry");
        std::env::set_var("FACTORY_CONFIG", &reg_path);
        let store = Store::open(&db_path).expect("open temp store");
        let drifted = store
            .create_task("drifted probe", "specrepo")
            .expect("create");
        seed_status_probe(
            &store,
            drifted,
            RiskTier::Tier2,
            true,
            &[
                ("planner", Some(300)),
                ("correctness", Some(400)),
                ("pr-agent", Some(200)),
                ("implementer", Some(200)),
                ("implementer", None),
            ],
        );
        let clean = store
            .create_task("clean probe", "specrepo")
            .expect("create");
        seed_status_probe(
            &store,
            clean,
            RiskTier::Tier3,
            false,
            &[("security", Some(300)), ("implementer", Some(300))],
        );
        let mut buf = Vec::new();
        cmd_status(Some(db_path.clone()), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        std::env::remove_var("FACTORY_CONFIG");
        assert!(
            text.contains(
                "drift: 1/2 tasks in specrepo drifted (planner lever: approve tightens scope)"
            ),
            "drift line missing: {text}"
        );
        assert!(
            text.contains(
                "OVERHEAD-ALERT overhead: tier Tier2 900/200 tokens \
                 (ratio 4.5, threshold 3 in config/repos.toml)"
            ),
            "alert line missing: {text}"
        );
        assert!(
            text.contains(
                "overhead: tier Tier3 300/300 tokens \
                 (ratio 1.0, threshold 3 in config/repos.toml)"
            ),
            "quiet overhead line missing: {text}"
        );
        assert!(
            !text.contains("OVERHEAD-ALERT overhead: tier Tier3"),
            "ratio 1.0 stays under the ceiling: {text}"
        );
        let _ = std::fs::remove_file(&reg_path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
    }

    #[test]
    fn cmd_status_prints_yolo_line_when_enabled() {
        // YOLO mode (owner directive) is an operator-visible daemon-wide
        // gate: `factory status` says so when the registry raises it, and
        // stays silent when it is off (the default).
        let _env = env_guard();
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pid = std::process::id();
        let db_path = std::env::temp_dir().join(format!("factory-cli-yolo-test-{pid}-{n}.sqlite3"));
        let reg_path = std::env::temp_dir().join(format!("factory-cli-yolo-test-{pid}-{n}.toml"));
        let _ = std::fs::remove_file(&db_path);
        std::fs::write(
            &reg_path,
            format!("{SPEC_REPO_TOML}\n[settings]\nself_modification = true\nyolo_mode = true\n"),
        )
        .expect("write fixture registry");
        std::env::set_var("FACTORY_CONFIG", &reg_path);
        let store = Store::open(&db_path).expect("open temp store");
        store.create_task("probe", "specrepo").expect("create");
        let mut buf = Vec::new();
        cmd_status(Some(db_path.clone()), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains("yolo_mode = true"),
            "yolo line missing: {text}"
        );
        // Off (no yolo key): no line at all.
        std::fs::write(&reg_path, SPEC_REPO_TOML).expect("rewrite fixture");
        let mut buf2 = Vec::new();
        cmd_status(Some(db_path.clone()), &mut buf2);
        let text2 = String::from_utf8(buf2).expect("utf8");
        std::env::remove_var("FACTORY_CONFIG");
        assert!(!text2.contains("yolo_mode"), "off means silent: {text2}");
        let _ = std::fs::remove_file(&reg_path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
    }

    /// The M6 P2 sensor at the actuator: `factory approve` prints the repo's
    /// drift rate when it is at or above that repo's `drift_warn_threshold`,
    /// reads the DEFAULT when the registry omits the knob and says so, names
    /// `config/repos.toml` when the repo declares it, goes quiet when the repo
    /// raises the knob above the rate, and — the round-2 finding — cannot fail
    /// the approve it decorates: an unreadable or unparseable registry removes
    /// the line and leaves the command's verdict alone.
    #[test]
    fn approve_voice_prints_the_drift_rate_at_the_decision_point() {
        use factory_core::repo::DEFAULT_DRIFT_WARN_THRESHOLD;
        use factory_core::tier::RiskTier;

        /// A `specrepo` task parked in `AwaitingPlanApproval` with a stored
        /// plan version, so `cmd_approve` has something real to bind.
        fn mk_pending(store: &Store, tag: &str, hash: &str) -> u64 {
            let id = store.create_task(tag, "specrepo").expect("create");
            store
                .record(
                    id,
                    &TaskEvent::PlanningStarted {
                        run_id: format!("p-{hash}"),
                    },
                    &format!("dw-plan-start-{id}"),
                )
                .expect("planning");
            store
                .record(
                    id,
                    &TaskEvent::PlanGenerated {
                        plan_version_id: 1,
                        hash: hash.into(),
                        tier: RiskTier::Tier1,
                    },
                    &format!("dw-plan-gen-{id}"),
                )
                .expect("plan");
            store
                .insert_plan_version(
                    id,
                    hash,
                    "## Touch src/c.rs only\n",
                    RiskTier::Tier1,
                    &["src/c.rs".into()],
                    &["tests pass".into()],
                    &[],
                )
                .expect("plan version");
            id
        }

        let _env = env_guard();
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pid = std::process::id();
        let db_path =
            std::env::temp_dir().join(format!("factory-cli-driftwarn-test-{pid}-{n}.sqlite3"));
        let reg_path =
            std::env::temp_dir().join(format!("factory-cli-driftwarn-test-{pid}-{n}.toml"));
        let _ = std::fs::remove_file(&db_path);
        let store = Store::open(&db_path).expect("open temp store");
        // Board: two `specrepo` tasks, one of them drifted ⇒ rate 0.5.
        let drifted = store
            .create_task("drifted probe", "specrepo")
            .expect("create");
        seed_status_probe(&store, drifted, RiskTier::Tier1, true, &[]);
        let pending = store
            .create_task("pending probe", "specrepo")
            .expect("create");
        store
            .record(
                pending,
                &TaskEvent::PlanningStarted {
                    run_id: "p-pending".into(),
                },
                &format!("dw-plan-start-{pending}"),
            )
            .expect("planning");
        store
            .record(
                pending,
                &TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "dw-hash-1".into(),
                    tier: RiskTier::Tier1,
                },
                &format!("dw-plan-gen-{pending}"),
            )
            .expect("plan");
        store
            .insert_plan_version(
                pending,
                "dw-hash-1",
                "## Touch src/a.rs only\n",
                RiskTier::Tier1,
                &["src/a.rs".into()],
                &["tests pass".into()],
                &[],
            )
            .expect("plan version");
        assert_eq!(
            store.drift_stats().expect("drift stats"),
            vec![("specrepo".to_string(), 1, 2)],
            "the fixture board drifts one task in two"
        );

        // Registry without the knob: the shipped default governs.
        std::fs::write(&reg_path, SPEC_REPO_TOML).expect("write fixture registry");
        std::env::set_var("FACTORY_CONFIG", &reg_path);
        assert_eq!(
            spec_repo_cfg().drift_warn_threshold(),
            DEFAULT_DRIFT_WARN_THRESHOLD,
            "absence is the shipped threshold, never an unmonitored repo"
        );
        let mut buf = Vec::new();
        cmd_approve(Some(db_path.clone()), pending, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains(&format!(
                "task {pending}: plan approved — bound to hash dw-hash-1"
            )),
            "the approve itself is unchanged: {text}"
        );
        assert!(
            text.contains(
                "DRIFT-WARN specrepo drifts 1/2 tasks (rate 0.50, threshold 0.40 the built-in default)"
            ),
            "the default-threshold warning is missing from the approve voice, and it must name \
             the default rather than a registry line that is not there: {text}"
        );

        // The same board, the repo raising its own threshold above the rate:
        // quiet, and the approve still binds. The board is topped up to 2/4
        // first so the rate (0.5) sits between the default (0.4) and the
        // override (0.9): silence here can only come from reading the field.
        std::fs::write(
            &reg_path,
            SPEC_REPO_TOML.replace(
                "secrets = [\"SPEC_REPO_TOKEN\"]",
                "secrets = [\"SPEC_REPO_TOKEN\"]\ndrift_warn_threshold = 0.9",
            ),
        )
        .expect("write overridden registry");
        for tag in ["overridden probe", "one more drifted"] {
            let id = store.create_task(tag, "specrepo").expect("create");
            let drifted = tag != "overridden probe";
            seed_status_probe(&store, id, RiskTier::Tier1, drifted, &[]);
        }
        assert_eq!(
            store.drift_stats().expect("drift stats"),
            vec![("specrepo".to_string(), 2, 4)],
            "the rate now sits between the default and the override"
        );
        let second = store
            .create_task("second pending", "specrepo")
            .expect("create");
        store
            .record(
                second,
                &TaskEvent::PlanningStarted {
                    run_id: "p-second".into(),
                },
                &format!("dw-plan-start-{second}"),
            )
            .expect("planning");
        store
            .record(
                second,
                &TaskEvent::PlanGenerated {
                    plan_version_id: 1,
                    hash: "dw-hash-2".into(),
                    tier: RiskTier::Tier1,
                },
                &format!("dw-plan-gen-{second}"),
            )
            .expect("plan");
        store
            .insert_plan_version(
                second,
                "dw-hash-2",
                "## Touch src/b.rs only\n",
                RiskTier::Tier1,
                &["src/b.rs".into()],
                &["tests pass".into()],
                &[],
            )
            .expect("plan version");
        let mut buf = Vec::new();
        cmd_approve(Some(db_path.clone()), second, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains(&format!(
                "task {second}: plan approved — bound to hash dw-hash-2"
            )),
            "the approve bound its plan while staying quiet: {text}"
        );
        assert!(
            !text.to_lowercase().contains("drift-warn"),
            "a repo above its own threshold stays quiet — no rate line and no blindness notice: {text}"
        );

        // A task whose repo is not in the registry has no knob to name: no
        // line, not a guessed one. The registry itself was readable, so the
        // sensor is not blind and prints nothing at all.
        let foreign = store
            .create_task("unregistered", "nowhere")
            .expect("create");
        seed_status_probe(&store, foreign, RiskTier::Tier1, true, &[]);
        let mut buf = Vec::new();
        cmd_approve(Some(db_path.clone()), foreign, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            !text.to_lowercase().contains("drift-warn"),
            "an unregistered repo prints no rate and no notice: {text}"
        );

        // The mirror case of the wording nit: a DECLARED knob warns, and then
        // the line names the file the reader can actually edit. The board is
        // 3/6 (rate 0.50) with the knob lowered to 0.3, so the only thing that
        // changed since the quiet case is which threshold the repo declared.
        std::fs::write(
            &reg_path,
            SPEC_REPO_TOML.replace(
                "secrets = [\"SPEC_REPO_TOKEN\"]",
                "secrets = [\"SPEC_REPO_TOKEN\"]\ndrift_warn_threshold = 0.3",
            ),
        )
        .expect("write lowered registry");
        let more = store
            .create_task("third drifted", "specrepo")
            .expect("create");
        seed_status_probe(&store, more, RiskTier::Tier1, true, &[]);
        assert_eq!(
            store.drift_stats().expect("drift stats"),
            vec![
                ("nowhere".to_string(), 1, 1),
                ("specrepo".to_string(), 3, 6)
            ],
            "specrepo now drifts three of six (and the unregistered probe still has its row)"
        );
        let declared = mk_pending(&store, "declared pending", "dw-hash-3");
        let mut buf = Vec::new();
        cmd_approve(Some(db_path.clone()), declared, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains(
                "DRIFT-WARN specrepo drifts 3/7 tasks (rate 0.43, threshold 0.30 in `config/repos.toml`)"
            ),
            "a declared knob must name the file that declares it (the rate counts the very task \
             being approved, since it is on the board when the number is read): {text}"
        );

        // The finding itself, now with the blindness made audible: a registry
        // the approve cannot use must not change what the approve did, nor the
        // code it exits with, and must not fall silent like a healthy board. A
        // `die` is not a catchable panic — process::exit takes the whole test
        // binary down — so reaching these assertions is the proof the death is
        // gone; the notice line is the proof the silence is not.
        std::fs::write(&reg_path, "]] not a registry at all\n").expect("write broken registry");
        let broken = mk_pending(&store, "broken-registry pending", "dw-hash-4");
        let mut buf = Vec::new();
        cmd_approve(Some(db_path.clone()), broken, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains(&format!(
                "task {broken}: plan approved — bound to hash dw-hash-4"
            )),
            "an unparseable registry cannot undo the approve it decorates: {text}"
        );
        assert!(
            !text.contains("DRIFT-WARN"),
            "no rate is claimed from a registry that could not be parsed: {text}"
        );
        assert!(
            text.contains(&format!(
                "drift-warn: no rate — registry unparseable at {}",
                reg_path.display()
            )),
            "the sensor must say it could not read the registry, naming the file the approve \
             itself acted against: {text}"
        );

        // A path the operator named that does not exist is the same blindness,
        // spelled `unreadable`, and still cannot fail the approve.
        let gone = std::env::temp_dir().join(format!("factory-cli-absent-registry-{pid}-{n}.toml"));
        std::env::set_var("FACTORY_CONFIG", &gone);
        let absent = mk_pending(&store, "absent-registry pending", "dw-hash-5");
        let mut buf = Vec::new();
        cmd_approve(Some(db_path.clone()), absent, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains(&format!(
                "task {absent}: plan approved — bound to hash dw-hash-5"
            )),
            "a named registry that is not there cannot fail a committed approve: {text}"
        );
        assert!(
            !text.contains("DRIFT-WARN"),
            "no rate is claimed from a registry that is not there: {text}"
        );
        assert!(
            text.contains(&format!(
                "drift-warn: no rate — registry unreadable at {}",
                gone.display()
            )),
            "a typo'd knob must not look like a repo with nothing to warn about: {text}"
        );

        // And the honest absence: nothing named, nothing installed on this
        // machine (the runner container has no `/opt/factory/config/repos.toml`
        // and a crate directory has no `config/repos.toml` beside it). Silence
        // is right here — there is no threshold to compare against and no knob
        // that could be mistyped — so this is the one advisory case that prints
        // nothing but the approve itself.
        std::env::remove_var("FACTORY_CONFIG");
        let unconfigured = mk_pending(&store, "no-registry pending", "dw-hash-6");
        let mut buf = Vec::new();
        cmd_approve(Some(db_path.clone()), unconfigured, &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(
            text.trim_end(),
            format!("task {unconfigured}: plan approved — bound to hash dw-hash-6"),
            "an unconfigured machine prints the approve and nothing else: {text}"
        );

        std::env::remove_var("FACTORY_CONFIG");
        let _ = std::fs::remove_file(&reg_path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
    }

    /// Walk a probe task from `Implementing` to `Merged` through the PR
    /// chain, the same sequence the store's own merged tests walk.
    fn to_merged_probe(store: &Store, id: u64) {
        let sha = format!("sha{id}");
        let steps = [
            TaskEvent::PrCreated {
                pr_number: 100 + id,
                head_sha: sha.clone(),
            },
            TaskEvent::CiStarted {
                head_sha: sha.clone(),
            },
            TaskEvent::ReviewStarted {
                head_sha: sha.clone(),
            },
            TaskEvent::FindingsConsolidated {
                head_sha: sha.clone(),
                blocking: 0,
            },
            TaskEvent::Merged { sha },
        ];
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store
                    .record(id, ev, &format!("probe-{id}-mrg-{i}"))
                    .expect("record"),
                "merge step {i}"
            );
        }
        assert_eq!(
            store.project(id).expect("project").state,
            TaskState::Merged,
            "the walk lands merged"
        );
    }

    /// The M6 exit instrument: `factory status` prints the weekly merge rate
    /// per repo from `Merged` event timestamps, and the 7-day window is real
    /// — the same board read eight days later reports zero, and an open PR
    /// never counts as a merge.
    #[test]
    fn cmd_status_prints_the_weekly_merge_line_with_its_window() {
        use factory_core::tier::RiskTier;
        let _env = env_guard();
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pid = std::process::id();
        let db_path =
            std::env::temp_dir().join(format!("factory-cli-merged7d-test-{pid}-{n}.sqlite3"));
        let reg_path =
            std::env::temp_dir().join(format!("factory-cli-merged7d-test-{pid}-{n}.toml"));
        let _ = std::fs::remove_file(&db_path);
        std::fs::write(&reg_path, SPEC_REPO_TOML).expect("write fixture registry");
        std::env::set_var("FACTORY_CONFIG", &reg_path);
        let store = Store::open(&db_path).expect("open temp store");
        for prompt in ["merged probe", "also merged"] {
            let id = store.create_task(prompt, "specrepo").expect("create");
            seed_status_probe(&store, id, RiskTier::Tier1, false, &[]);
            to_merged_probe(&store, id);
        }
        let open = store
            .create_task("open pr probe", "specrepo")
            .expect("create");
        seed_status_probe(&store, open, RiskTier::Tier1, false, &[]);
        store
            .record(
                open,
                &TaskEvent::PrCreated {
                    pr_number: 9,
                    head_sha: "open".into(),
                },
                &format!("merged7d-open-{open}"),
            )
            .expect("open pr");

        let now = Utc::now();
        let mut buf = Vec::new();
        cmd_status_at(Some(db_path.clone()), now, &mut buf);
        let fresh = String::from_utf8(buf).expect("utf8");
        assert!(
            fresh.contains("merged 7d: 2 (specrepo 2)"),
            "the weekly merge line is missing or miscounted: {fresh}"
        );
        assert!(
            !fresh.contains("merged 7d: 3"),
            "the open PR is not a merge: {fresh}"
        );

        let mut aged_buf = Vec::new();
        cmd_status_at(
            Some(db_path.clone()),
            now + chrono::TimeDelta::try_days(8).expect("8 days"),
            &mut aged_buf,
        );
        let aged = String::from_utf8(aged_buf).expect("utf8");
        assert!(
            aged.contains("merged 7d: 0 (no merges in the window)"),
            "a window past both merges prints the zero line, not the stale count: {aged}"
        );

        std::env::remove_var("FACTORY_CONFIG");
        let _ = std::fs::remove_file(&reg_path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
    }

    /// the command's file is read back — task identity, the full event log
    /// as `Recorded` JSON, and every collection present as an array.
    #[test]
    fn cmd_export_writes_one_parseable_line_per_task() {
        // `laya_inventory` reads $FACTORY_CONFIG fail-closed: a NAMED but
        // unreadable registry is `die` — process::exit takes the whole test
        // binary down — and the drift-warn test points that knob at an
        // absent path mid-test. Guard and declare the knob unset: the export
        // assertions never depend on a registry (same hygiene as the deploy
        // tests, which clear their knobs first).
        let _env = env_guard();
        std::env::remove_var("FACTORY_CONFIG");
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pid = std::process::id();
        let db_path =
            std::env::temp_dir().join(format!("factory-cli-export-test-{pid}-{n}.sqlite3"));
        let out_path =
            std::env::temp_dir().join(format!("factory-cli-export-test-{pid}-{n}.jsonl"));
        let _ = std::fs::remove_file(&db_path);
        let store = Store::open(&db_path).expect("open temp store");
        let id = store
            .create_task("export probe", "specrepo")
            .expect("create");
        store
            .record(
                id,
                &TaskEvent::PlanningStarted {
                    run_id: "plan-1".into(),
                },
                "exp:plan",
            )
            .expect("record");
        // G12: a finished run's wall clock rides the export as a JSON
        // number; a run never finished as null (unknown, never zero).
        store
            .start_run(id, "factory-task1-implementer-1", 1, "implementer")
            .expect("start run");
        store
            .finish_run(
                "factory-task1-implementer-1",
                factory_store::RunStatusName::Completed,
                None,
                None,
                Some(10),
                Some(1),
            )
            .expect("finish run");
        store
            .start_run(id, "factory-task1-implementer-2", 2, "implementer")
            .expect("start unfinished run");
        // G2 alignment export contract: findings ship with the human
        // reclassification stamp. Insert two, reclassify one to
        // false_positive; the export must carry the actor (and null for
        // the untouched row) — without the stamp a reclassification and a
        // reviewer-self-filed false positive are indistinguishable.
        use factory_core::finding::{Finding, Severity};
        let mk_finding = |file: &str, line: u32, class: FindingClass| Finding {
            reviewer: "correctness".into(),
            head_sha: "sha-exp".into(),
            file: file.into(),
            line,
            severity: Severity::Minor,
            class,
            rationale: "r".into(),
            suggested_fix: None,
        };
        assert!(store
            .insert_finding(
                id,
                "rev-exp-1",
                &mk_finding("src/a.rs", 3, FindingClass::BlockingDefect)
            )
            .expect("insert finding 1"));
        assert!(store
            .insert_finding(
                id,
                "rev-exp-2",
                &mk_finding("src/b.rs", 9, FindingClass::NonBlockingSuggestion)
            )
            .expect("insert finding 2"));
        let exp_findings = store
            .findings_all_with_reclass(id)
            .expect("findings with reclass");
        assert!(store
            .reclassify_finding(
                exp_findings[1].0,
                FindingClass::FalsePositive,
                "export-actor"
            )
            .expect("reclassify"));
        let id2 = store.create_task("second task", "other").expect("create");
        drop(store);
        cmd_export(Some(db_path.clone()), out_path.clone());
        let text = std::fs::read_to_string(&out_path).expect("export written");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("each line parses as JSON"))
            .collect();
        assert_eq!(lines.len(), 2, "one line per task");
        assert_eq!(lines[0]["task_id"], id);
        assert_eq!(lines[1]["task_id"], id2);
        assert_eq!(lines[0]["repo"], "specrepo");
        assert_eq!(lines[0]["prompt"], "export probe", "genesis prompt");
        // The seeding appended `PlanningStarted` on top of the genesis
        // event, so the replay projects `Planning` — the export line
        // carries the projected state, not the genesis-only "Received".
        assert_eq!(lines[0]["state"], "Planning", "projection state");
        let events = lines[0]["events"].as_array().expect("events array");
        assert_eq!(events.len(), 2, "genesis + PlanningStarted, seq order");
        assert_eq!(events[0]["event"]["type"], "task_created");
        assert_eq!(
            events[0]["dedup_key"],
            format!("task:{id}:created"),
            "Recorded verbatim"
        );
        assert_eq!(events[1]["event"]["type"], "planning_started");
        assert_eq!(lines[1]["events"].as_array().unwrap().len(), 1);
        for key in [
            "plan_versions",
            "runs",
            "findings",
            "verdicts",
            "escalations",
            "outcome_regressions",
        ] {
            assert!(
                lines[0][key].is_array(),
                "{key} present as array: {}",
                lines[0]
            );
        }
        let runs0 = lines[0]["runs"].as_array().expect("runs array");
        assert_eq!(runs0.len(), 2, "finished AND running rows export");
        assert!(
            runs0[0]["duration_secs"].is_number(),
            "finished run carries its wall clock: {}",
            runs0[0]
        );
        assert!(
            runs0[1]["duration_secs"].is_null(),
            "unfinished run's duration is null, never 0: {}",
            runs0[1]
        );
        // G2: the reclassification stamp ships — null on the untouched
        // row, the human actor on the reclassified one, with `class`
        // overwritten in place (the seed reads exactly this key).
        let exp_lines_findings = lines[0]["findings"].as_array().expect("findings array");
        assert_eq!(exp_lines_findings.len(), 2);
        assert!(
            exp_lines_findings[0]["reclassified_by"].is_null(),
            "untouched finding stamps null: {}",
            exp_lines_findings[0]
        );
        assert_eq!(exp_lines_findings[1]["reclassified_by"], "export-actor");
        assert_eq!(exp_lines_findings[1]["finding"]["class"], "false_positive");
        // The second task's line is empty-collection clean and one line
        // (no embedded newline broke the JSONL framing).
        assert_eq!(lines[1]["plan_versions"].as_array().unwrap().len(), 0);
        let _ = std::fs::remove_file(&out_path);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
    }

    /// M5 review round-1 finding 2: the export ships events/findings/
    /// verdicts/escalations verbatim, and the store writes those RAW —
    /// redaction was only ever a TRACE-insert invariant. An inventory
    /// secret value pasted into a task prompt must not survive into the
    /// line, and a pattern secret must fall to the deterministic passes
    /// even with an empty inventory (the line stays parseable JSONL).
    #[test]
    fn laya_line_scrubs_secrets_before_the_file_writes() {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pid = std::process::id();
        let db_path =
            std::env::temp_dir().join(format!("factory-cli-export-scrub-{pid}-{n}.sqlite3"));
        let _ = std::fs::remove_file(&db_path);
        let store = Store::open(&db_path).expect("open temp store");
        let secret = format!("zzzSecretValue{}", "123456789");
        let id = store
            .create_task(&format!("rotate {secret} and ship it"), "specrepo")
            .expect("create");
        let rows = store.all_tasks().expect("rows");
        let row = rows.iter().find(|r| r.id == id).expect("row");
        let inv = [("DISCORD_BOT_TOKEN", secret.as_str())];
        let line = laya_line(&store, row, &inv).expect("line");
        assert!(
            !line.contains(&secret),
            "inventory value rode raw into the export: {line}"
        );
        assert!(
            line.contains("[redacted:DISCORD_BOT_TOKEN]"),
            "scrub marker missing: {line}"
        );
        serde_json::from_str::<serde_json::Value>(&line).expect("scrubbed line still parses");
        // Pattern pass needs no inventory: a GitHub-shaped token scrubs
        // even when the value is nowhere in the env.
        let pat = format!("ghp_{}", "A1b2C3d4E5f6G7h8I9j0Kl");
        let id2 = store
            .create_task(&format!("leak {pat} here"), "specrepo")
            .expect("create2");
        let rows2 = store.all_tasks().expect("rows2");
        let row2 = rows2.iter().find(|r| r.id == id2).expect("row2");
        let line2 = laya_line(&store, row2, &[]).expect("line2");
        assert!(
            !line2.contains(&pat),
            "pattern secret survived an empty inventory: {line2}"
        );
        assert!(
            line2.contains("[redacted:pattern]"),
            "pass-3 marker: {line2}"
        );
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
    }

    // ── M5 deploy ownership wiring ─────────────────────────────────────────

    /// In-process scripted [`Runner`] for the deploy wiring tests (the
    /// crate's own `fake::FakeRunner` is `#[cfg(test)]` and does not cross
    /// crate boundaries): records every command it is handed and replays
    /// the queued [`Run`]s in order. No process, no network.
    #[derive(Default)]
    struct ScriptedRunner {
        steps: std::cell::RefCell<std::collections::VecDeque<factory_deploy::ssh::Run>>,
        calls: std::cell::RefCell<Vec<String>>,
    }

    impl ScriptedRunner {
        fn ok(&self, stdout: impl Into<String>) -> &ScriptedRunner {
            self.push(factory_deploy::ssh::Run {
                code: Some(0),
                stdout: stdout.into(),
                stderr: String::new(),
            })
        }
        fn fail(&self, stderr: impl Into<String>) -> &ScriptedRunner {
            self.push(factory_deploy::ssh::Run {
                code: Some(1),
                stdout: String::new(),
                stderr: stderr.into(),
            })
        }
        fn push(&self, r: factory_deploy::ssh::Run) -> &ScriptedRunner {
            self.steps.borrow_mut().push_back(r);
            self
        }
        fn cmds(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl Runner for ScriptedRunner {
        fn run(
            &self,
            cmd: &str,
            _stdin: Option<&str>,
            _timeout_ms: u64,
        ) -> factory_deploy::ssh::Run {
            self.calls.borrow_mut().push(cmd.to_string());
            self.steps
                .borrow_mut()
                .pop_front()
                .expect("ScriptedRunner: scripted steps exhausted")
        }
    }

    /// The full `deploy` grammar parses: repo + stage subcommands, the
    /// per-stage flags (`--ref`, `--sha`, `--dry-run`), and `self` spelled
    /// exactly as the driver is spelled in the registry.
    #[test]
    fn cli_grammar_accepts_deploy_stages() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        let cli = <Cli as clap::Parser>::try_parse_from([
            "factory",
            "deploy",
            "discordmod",
            "build",
            "--ref",
            "release-7",
            "--dry-run",
        ])
        .expect("build stage parses");
        match cli.cmd {
            Command::Deploy { repo, stage, .. } => match stage {
                DeployStage::Build { r#ref, dry_run } => {
                    assert_eq!(repo, "discordmod");
                    assert_eq!(r#ref.as_deref(), Some("release-7"));
                    assert!(dry_run);
                }
                other => {
                    let _ = other;
                    panic!("wrong stage")
                }
            },
            _ => panic!("wrong subcommand"),
        }
        let cli = <Cli as clap::Parser>::try_parse_from([
            "factory",
            "deploy",
            "discordmod",
            "--config",
            "/c.toml",
            "deploy",
            "--sha",
            "0123456789abcdef0123456789abcdef01234567",
        ])
        .expect("deploy stage parses");
        match cli.cmd {
            Command::Deploy { config, stage, .. } => match stage {
                DeployStage::Deploy { sha, dry_run } => {
                    assert_eq!(config, Some(PathBuf::from("/c.toml")));
                    assert_eq!(
                        sha.as_deref(),
                        Some("0123456789abcdef0123456789abcdef01234567")
                    );
                    assert!(!dry_run);
                }
                other => {
                    let _ = other;
                    panic!("wrong stage")
                }
            },
            _ => panic!("wrong subcommand"),
        }
        // `self` is spelled like the registry driver, not the Rust keyword.
        <Cli as clap::Parser>::try_parse_from(["factory", "deploy", "factory", "self"])
            .expect("self stage parses");
        <Cli as clap::Parser>::try_parse_from([
            "factory",
            "deploy",
            "discordmod",
            "rollback",
            "--dry-run",
        ])
        .expect("rollback parses");
        <Cli as clap::Parser>::try_parse_from(["factory", "deploy", "discordmod", "verify"])
            .expect("verify parses");
        // No stage is not a deploy: the stage subcommand is mandatory.
        assert!(<Cli as clap::Parser>::try_parse_from(["factory", "deploy", "factory"]).is_err());
    }

    /// C2 fault-injection (i): mid-deploy crash idempotence. The detached
    /// restart can SIGTERM the deploying process mid-run; crash recovery
    /// then RE-RUNS the self deploy. With the same head sha and the unit
    /// already active, the crate's idempotence guard must make the re-entry
    /// a no-op: restart skipped AND no second history append (a second arm
    /// would only self-kill the caller's own run a second time). The test
    /// also proves the CLI-level resolution hands the guard the REGISTRY's
    /// dir — resolved to any other clone, the guard looks at the wrong
    /// history file and never fires.
    #[test]
    fn deploy_self_crash_resume_skips_the_second_history_append() {
        let _env = env_guard();
        const SHA40: &str = "0123456789abcdef0123456789abcdef01234567";
        for k in [
            "DEPLOY_DRIVER",
            "DEPLOY_HOST",
            "DEPLOY_USER",
            "DEPLOY_KEY",
            "DEPLOY_DIR",
            "DEPLOY_REPO",
            "DEPLOY_IMAGE_REPO",
            "DEPLOY_BASE_BRANCH",
            "DEPLOY_ACTOR",
            "FACTORY_DEPLOY_FORCE",
        ] {
            std::env::remove_var(k);
        }
        let cfg = DeployCfg {
            driver: Some("self".into()),
            dir: Some("/home/factory/factory".into()),
            repo_url: Some("git@github.com:Ajohnson-1/factory.git".into()),
            image_repo: None,
            base_branch: Some("master".into()),
            user: None,
            key_path: None,
        };
        let spec = resolve_deploy_spec(&cfg, true).expect("the self driver needs no DEPLOY_HOST");
        assert_eq!(spec.driver, Driver::SelfDriver);
        assert!(spec.host.is_none(), "in-place deploy carries no host");
        assert_eq!(
            spec.dir, "/home/factory/factory",
            "the guard fires on the clone the registry names, never the crate default"
        );
        let dir = spec.dir.clone();
        let mut noout = |_: &str| {};

        // First deploy: no history file yet ⇒ the arm path runs and exactly
        // one entry is appended.
        let r1 = ScriptedRunner::default();
        r1.ok("") // test -d .git
            .ok("") // status --porcelain (clean)
            .ok("") // fetch origin
            .ok("refs/heads/master\n") // symbolic-ref ⇒ attached
            .ok("") // merge --ff-only
            .ok(format!("{SHA40}\n")) // rev-parse HEAD
            .ok("0123456\n") // rev-parse --short=7
            .fail("no such file") // cat .deploy-history ⇒ nothing deployed
            .ok("") // systemd-run arm
            .ok(""); // history append
        let o1 = self_deploy(&r1, &spec, &mut noout).expect("first deploy arms the restart");
        assert!(!o1.skipped && o1.restart_armed);
        assert!(
            r1.cmds()
                .iter()
                .any(|c| c.contains(&format!(">> {dir}/.deploy-history"))),
            "the first deploy appended no history: {:?}",
            r1.cmds()
        );

        // Crash-resume re-entry: same head sha, last entry on THIS sha, unit
        // ACTIVE ⇒ skip. Scripted identically except the history now carries
        // the first run's entry.
        let entry = format!(
            "{{\"ts\":\"2026-12-03T00:00:00.000Z\",\"sha\":\"{SHA40}\",\"short\":\"0123456\",\"image\":\"daemon\",\"actor\":\"crash-resume\",\"action\":\"deploy\"}}\n"
        );
        let r2 = ScriptedRunner::default();
        r2.ok("")
            .ok("")
            .ok("")
            .ok("refs/heads/master\n")
            .ok("")
            .ok(format!("{SHA40}\n"))
            .ok("0123456\n")
            .ok(entry) // cat .deploy-history ⇒ last deploy == HEAD sha
            .ok("active\n"); // systemctl --user is-active ⇒ code 0
        let o2 = self_deploy(&r2, &spec, &mut noout).expect("crash re-entry must no-op, not fail");
        assert!(o2.skipped);
        assert!(!o2.restart_armed, "a second arm would self-kill again");
        assert_eq!(o2.sha, SHA40);
        let cmds = r2.cmds();
        assert!(
            cmds.iter()
                .any(|c| c.contains("is-active factory-daemon.service")),
            "the guard must check the unit before skipping: {cmds:?}"
        );
        assert!(
            cmds.iter()
                .all(|c| !c.contains(">>") && !c.contains("systemd-run --user")),
            "skip means NO history append and NO second arm: {cmds:?}"
        );
        std::env::remove_var("DEPLOY_DRIVER");
    }

    /// C2 fault-injection (ii): a git/GitHub fetch hard-fail mid-stage exits
    /// 1 as `Remote` with the failing step recorded, and NEVER appends
    /// history — build touches `.deploy-history` not at all, and deploy
    /// appends only after every remote step succeeded (append-only truth: a
    /// failed stage leaves no trace). Note build's OWN fetch failure is the
    /// crate's exit-2 preflight WITH the deploy-key hint; the hard-fail
    /// Remote mapping is the `run_checked` seam (`cat-file/fetch` during
    /// deploy, `archive extract` mid-build). Also pins the CLI precedence
    /// seam: the registry's dir/image_repo override the DEPLOY_* env values.
    #[test]
    fn deploy_fetch_hard_fail_exits_remote_and_never_appends_history() {
        let _env = env_guard();
        const SHA40: &str = "0123456789abcdef0123456789abcdef01234567";
        for k in [
            "DEPLOY_DRIVER",
            "DEPLOY_HOST",
            "DEPLOY_USER",
            "DEPLOY_KEY",
            "DEPLOY_DIR",
            "DEPLOY_REPO",
            "DEPLOY_IMAGE_REPO",
            "DEPLOY_BASE_BRANCH",
            "DEPLOY_ACTOR",
        ] {
            std::env::remove_var(k);
        }
        std::env::set_var("DEPLOY_HOST", "deploy.example");
        std::env::set_var("DEPLOY_DIR", "/env/override-me");
        std::env::set_var("DEPLOY_IMAGE_REPO", "env.example/nope");
        let cfg = DeployCfg {
            driver: Some("docker-ssh".into()),
            dir: Some("/opt/discord-bot".into()),
            repo_url: Some("git@github.com:Ajohnson-1/discord-bot.git".into()),
            image_repo: Some("ghcr.io/ajohnson-1/discord-bot".into()),
            base_branch: Some("master".into()),
            user: None,
            key_path: None,
        };
        let spec = resolve_deploy_spec(&cfg, true).expect("DEPLOY_HOST set ⇒ resolves");
        assert_eq!(spec.driver, Driver::DockerSsh);
        // The --dry-run resolution of the SAME repo with NO host: the
        // zero-remote-calls promise means the host guard must not fire
        // here (review round-1 minor; live probe found the exit-2 dead
        // end). require_host=true on the same env stays exit 2.
        std::env::remove_var("DEPLOY_HOST");
        let printed = resolve_deploy_spec(&cfg, false).expect("dry-run prints without a host");
        assert!(printed.host.is_none());
        let e = resolve_deploy_spec(&cfg, true)
            .expect_err("a talking docker-ssh stage still fails closed without the host");
        assert_eq!(e.exit_code(), 2);
        std::env::set_var("DEPLOY_HOST", "deploy.example");
        assert_eq!(spec.dir, "/opt/discord-bot", "registry beats env");
        assert_eq!(
            spec.image_repo, "ghcr.io/ajohnson-1/discord-bot",
            "registry beats env"
        );
        assert_eq!(
            spec.host.as_deref(),
            Some("deploy.example"),
            "env supplies the host"
        );
        let mut noout = |_: &str| {};

        // Whole scripted build (bootstrap hits, fetch hits, build green):
        // the BUILD path never writes .deploy-history at all.
        let r = ScriptedRunner::default();
        r.ok("") // mkdir src
            .ok("") // ssh-keygen bootstrap
            .ok("") // ssh config wiring
            .ok("") // git init --bare
            .ok("") // remote add origin
            .ok("") // known_hosts probe hit ⇒ no keyscan seed
            .ok("") // fetch --prune origin
            .ok(format!("{SHA40}\n")) // ref resolution chain
            .ok("0123456\n") // rev-parse --short=7
            .ok("") // work reset
            .ok("") // archive extract
            .ok(""); // docker build
        let o = build_ref(&r, &spec, "master", &mut noout).expect("scripted build succeeds");
        assert_eq!(o.image, "ghcr.io/ajohnson-1/discord-bot:sha-0123456");
        assert!(
            r.cmds().iter().all(|c| !c.contains(".deploy-history")),
            "build never appends history: {:?}",
            r.cmds()
        );

        // The git hard-fails MID-build (archive extract dies): exit 1,
        // Remote with the step recorded, and the scripted calls prove no
        // history was written before the failure.
        let r2 = ScriptedRunner::default();
        r2.ok("")
            .ok("")
            .ok("")
            .ok("")
            .ok("")
            .ok("")
            .ok("")
            .ok(format!("{SHA40}\n"))
            .ok("0123456\n")
            .ok("")
            .fail("tar: unexpected end of file");
        let e = build_ref(&r2, &spec, "master", &mut noout)
            .expect_err("mid-build git failure surfaces");
        assert_eq!(e.exit_code(), 1, "{e}");
        match &e {
            factory_deploy::driver::DeployError::Remote { step, code, .. } => {
                assert_eq!(step, "archive extract");
                assert_eq!(*code, Some(1));
            }
            other => panic!("expected Remote, got {other:?}"),
        }
        assert!(
            r2.cmds().iter().all(|c| !c.contains(".deploy-history")),
            "{:?}",
            r2.cmds()
        );

        // The FETCH itself hard-fails mid-deploy (fetch-on-miss, the deploy
        // path): exit 1, step "cat-file/fetch", zero history writes.
        let r3 = ScriptedRunner::default();
        r3.ok("") // test -d clone ⇒ host bootstrapped
            .fail("git fetch: fatal: unable to access origin");
        let e = deploy_sha(&r3, &spec, SHA40, &mut noout)
            .expect_err("fetch hard-fail must fail the deploy");
        assert_eq!(e.exit_code(), 1, "{e}");
        match &e {
            factory_deploy::driver::DeployError::Remote { step, code, .. } => {
                assert_eq!(step, "cat-file/fetch");
                assert_eq!(*code, Some(1));
            }
            other => panic!("expected Remote, got {other:?}"),
        }
        assert!(
            r3.cmds().iter().all(|c| !c.contains(".deploy-history")),
            "a failed deploy leaves no history trace: {:?}",
            r3.cmds()
        );
        for k in [
            "DEPLOY_HOST",
            "DEPLOY_DIR",
            "DEPLOY_IMAGE_REPO",
            "DEPLOY_DRIVER",
        ] {
            std::env::remove_var(k);
        }
    }

    /// Daemon boot overlay (web UI plan Q3, AC2): an EMPTY store leaves the
    /// baked registry/prompts byte-identical (they are never rewritten
    /// without overrides) and records the boot snapshot; a SAVED override
    /// materializes the effective registry back into the seed path (the
    /// override present, the document still parses) and the snapshot
    /// reflects it. Files outside the temp dirs are never touched — the
    /// step only ever writes the two paths it is given.
    #[test]
    fn daemon_boot_overlay_materializes_effective_and_preserves_seed() {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("factory-cli-overlay-{pid}-{n}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("prompts")).unwrap();
        let registry = dir.join("repos.toml");
        let seed_text = SPEC_REPO_TOML.to_string();
        std::fs::write(&registry, &seed_text).unwrap();
        std::fs::write(dir.join("prompts").join("planner.md"), "seed planner").unwrap();
        let db_path = dir.join("factory.sqlite3");
        let store = Store::open(&db_path).expect("open temp store");

        // Empty store: files byte-identical, snapshot recorded.
        daemon_settings_overlay_at(&store, &registry, &dir.join("prompts")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&registry).unwrap(),
            seed_text,
            "an empty store leaves the baked registry byte-identical"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("prompts").join("planner.md")).unwrap(),
            "seed planner",
            "an empty store leaves the baked prompts byte-identical"
        );
        assert!(
            factory_store::settings::boot_snapshot(&store)
                .unwrap()
                .is_some(),
            "the boot snapshot records even with no overrides"
        );

        // Saved override: the effective registry materializes (override
        // present, document still parses); the snapshot reflects it.
        factory_store::settings::save(
            &store,
            factory_store::settings::CAT_GLOBAL,
            "max_parallel_tasks",
            "7",
            "operator",
        )
        .unwrap();
        daemon_settings_overlay_at(&store, &registry, &dir.join("prompts")).unwrap();
        let materialized = std::fs::read_to_string(&registry).unwrap();
        assert_ne!(materialized, seed_text, "the override rewrites the file");
        assert_eq!(load_settings(&materialized).max_parallel_tasks(), 7);
        assert!(parse_registry(&materialized).is_ok());
        let snap = factory_store::settings::boot_snapshot(&store)
            .unwrap()
            .unwrap();
        assert_eq!(snap.payload.settings.max_parallel_tasks(), 7);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Two-repo follow-up fixture: `followrepo` (schedulable) and
    /// `selfrepo` (the factory's own entry — refused while the
    /// self-modification gate is down, the composition
    /// `settings_gate_refuses_factory_entry_in_cmd_run` asserts). No
    /// `[settings]` table at all: every gate closed (11A §2).
    const FOLLOWUP_REPO_TOML: &str = r#"
[[repos]]
name = "followrepo"
github = { owner = "tester", repo = "FollowRepo" }
checkout = "/src/FollowRepo"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["cargo test --workspace"]
protected_paths = ["Makefile"]
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = []
reviewers = ["correctness"]
registries = ["crates.io"]
egress_allow = []
secrets = []

[[repos]]
name = "selfrepo"
github = { owner = "tester", repo = "SelfRepo" }
checkout = "/src/SelfRepo"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["make test"]
protected_paths = ["Makefile"]
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = []
reviewers = ["correctness"]
registries = []
egress_allow = []
secrets = []
is_factory = true
"#;

    // ------------------------------------------------- agent readiness ----

    /// A registry entry with both check lists populated — the live
    /// registry's shape — scored against the fact root's files.
    const READINESS_REPO_TOML: &str = r#"
[[repos]]
name = "specrepo"
github = { owner = "tester", repo = "SpecRepo" }
checkout = "/src/SpecRepo"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["cargo test --workspace"]
protected_paths = []
env_allowlist = ["PATH"]
worktrees_root = "/worktrees"
required_checks = ["fmt + clippy + test"]
reviewers = ["correctness"]
registries = ["crates.io"]
egress_allow = []
secrets = []
"#;

    /// A temp fact root for the readiness tests: the registry sits at
    /// `<root>/config/repos.toml`, so `fact_root`'s grandparent branch
    /// resolves to `<root>` deterministically (no is_factory entry in the
    /// fixtures). The directories the facts read and the baseline writes
    /// into exist empty; each test fills what it needs.
    fn readiness_fixture(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "factory-cli-readiness-{}-{n}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for dir in [
            "config",
            "docs/onboarding",
            "images/runner-rust",
            "images/runner-node",
            "eval",
        ] {
            std::fs::create_dir_all(root.join(dir)).expect("fixture dir");
        }
        root
    }

    /// `factory readiness` (pin mode): the 4-axis table for every
    /// registered repo, the baseline written to `<root>/eval/readiness.json`
    /// with points + all four axes, and the commit-to-pin hint. All facts
    /// present + both check lists populated = 4/4.
    #[test]
    fn readiness_pin_writes_the_baseline_and_scores_the_facts() {
        let root = readiness_fixture("pin");
        std::fs::write(root.join("config/repos.toml"), READINESS_REPO_TOML).expect("registry");
        std::fs::write(root.join("docs/onboarding/specrepo.md"), "# preflight\n").expect("doc");
        std::fs::write(root.join("images/runner-rust/Dockerfile"), "FROM rust:1\n")
            .expect("dockerfile");
        let mut buf = Vec::new();
        let code = cmd_readiness(false, Some(root.join("config/repos.toml")), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(code, 0, "pin mode exits 0: {text}");
        let row = text
            .lines()
            .find(|l| l.starts_with("specrepo"))
            .unwrap_or_else(|| panic!("table line missing: {text}"));
        assert!(row.contains("4/4"), "specrepo scores 4/4: {row}");
        assert!(
            text.contains("commit it to pin"),
            "pin hint missing: {text}"
        );
        let baseline: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("eval/readiness.json")).expect("baseline written"),
        )
        .expect("baseline parses");
        assert_eq!(
            baseline["repos"]["specrepo"]["points"],
            serde_json::json!(4)
        );
        assert_eq!(
            baseline["repos"]["specrepo"]["axes"]["checks"],
            serde_json::json!(true)
        );
        assert_eq!(
            baseline["repos"]["specrepo"]["axes"]["docs"],
            serde_json::json!(true)
        );
        assert!(
            baseline["pinned_at"]
                .as_str()
                .is_some_and(|s| s.ends_with('Z')),
            "pinned_at is a UTC stamp: {baseline}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `factory readiness --check`: exit 0 at the pinned baseline; exit 1
    /// naming the repo, the points on both sides, and the lost axis when a
    /// fact degrades (the onboarding doc dropped here).
    #[test]
    fn readiness_check_passes_at_baseline_and_fails_on_degradation() {
        let root = readiness_fixture("check");
        std::fs::write(root.join("config/repos.toml"), READINESS_REPO_TOML).expect("registry");
        std::fs::write(root.join("docs/onboarding/specrepo.md"), "# preflight\n").expect("doc");
        std::fs::write(root.join("images/runner-rust/Dockerfile"), "FROM rust:1\n")
            .expect("dockerfile");
        let config = root.join("config/repos.toml");
        // Pin first: the baseline exists at 4/4.
        let mut buf = Vec::new();
        assert_eq!(cmd_readiness(false, Some(config.clone()), &mut buf), 0);
        // At baseline: the gate passes.
        let mut buf = Vec::new();
        let code = cmd_readiness(true, Some(config.clone()), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(code, 0, "at-baseline check exits 0: {text}");
        assert!(
            text.contains("at or above the pinned baseline"),
            "pass summary missing: {text}"
        );
        // Degrade: drop the onboarding doc -> docs axis lost, exit 1.
        std::fs::remove_file(root.join("docs/onboarding/specrepo.md")).expect("remove doc");
        let mut buf = Vec::new();
        let code = cmd_readiness(true, Some(config.clone()), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(code, 1, "degraded check exits 1: {text}");
        assert!(
            text.contains("DEGRADED specrepo 3/4 < pinned 4/4"),
            "degraded line missing: {text}"
        );
        assert!(
            text.contains("axes lost: docs"),
            "lost axis missing: {text}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `factory readiness --check` without a pinned baseline: exit 1 with
    /// the pin hint — a gate with nothing pinned never passes silently.
    #[test]
    fn readiness_check_fails_without_a_baseline_naming_the_pin_hint() {
        let root = readiness_fixture("nobaseline");
        std::fs::write(root.join("config/repos.toml"), READINESS_REPO_TOML).expect("registry");
        let mut buf = Vec::new();
        let code = cmd_readiness(true, Some(root.join("config/repos.toml")), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(code, 1, "missing baseline exits 1: {text}");
        assert!(
            text.contains("no usable pinned baseline"),
            "missing-baseline line: {text}"
        );
        assert!(
            text.contains("factory readiness"),
            "pin hint missing: {text}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `factory readiness --check` against a baseline that no longer
    /// matches the registry: STALE (baseline repo gone) and UNPINNED
    /// (registry repo never pinned) both fail — a registry change demands
    /// a re-pin, loud beats silent. Unparseable baseline JSON: the pin
    /// hint, never a silent pass.
    #[test]
    fn readiness_check_fails_on_baseline_registry_mismatch_and_garbage() {
        // STALE: the baseline pins a repo the registry no longer carries.
        let root = readiness_fixture("stale");
        std::fs::write(root.join("config/repos.toml"), READINESS_REPO_TOML).expect("registry");
        std::fs::write(
            root.join("eval/readiness.json"),
            r#"{"pinned_at":"2026-12-16T00:00:00Z","repos":{"specrepo":{"points":4,"axes":{"checks":true,"required_checks":true,"runner":true,"docs":true}},"ghost":{"points":2,"axes":{"checks":true,"required_checks":false,"runner":false,"docs":false}}}}"#,
        )
        .expect("baseline");
        let mut buf = Vec::new();
        let code = cmd_readiness(true, Some(root.join("config/repos.toml")), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(code, 1, "stale baseline exits 1: {text}");
        assert!(text.contains("STALE ghost"), "stale line missing: {text}");
        let _ = std::fs::remove_dir_all(&root);

        // UNPINNED: the baseline carries only a repo the registry dropped.
        let root = readiness_fixture("unpinned");
        std::fs::write(root.join("config/repos.toml"), READINESS_REPO_TOML).expect("registry");
        std::fs::write(
            root.join("eval/readiness.json"),
            r#"{"pinned_at":"2026-12-16T00:00:00Z","repos":{"ghost":{"points":2,"axes":{"checks":true,"required_checks":false,"runner":false,"docs":false}}}}"#,
        )
        .expect("baseline");
        let mut buf = Vec::new();
        let code = cmd_readiness(true, Some(root.join("config/repos.toml")), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(code, 1, "unpinned registry repo exits 1: {text}");
        assert!(
            text.contains("UNPINNED specrepo"),
            "unpinned line missing: {text}"
        );
        let _ = std::fs::remove_dir_all(&root);

        // Garbage baseline: the pin hint, never a silent pass.
        let root = readiness_fixture("garbage");
        std::fs::write(root.join("config/repos.toml"), READINESS_REPO_TOML).expect("registry");
        std::fs::write(root.join("eval/readiness.json"), "not json at all").expect("baseline");
        let mut buf = Vec::new();
        let code = cmd_readiness(true, Some(root.join("config/repos.toml")), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(code, 1, "unparseable baseline exits 1: {text}");
        assert!(
            text.contains("no usable pinned baseline"),
            "missing-baseline line: {text}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Improvement is NOT a failure: the gate catches degradation (P2.8),
    /// so a repo above its pin prints IMPROVED + the re-pin hint and exits 0.
    #[test]
    fn readiness_check_reports_improvement_without_failing() {
        let root = readiness_fixture("improved");
        std::fs::write(root.join("config/repos.toml"), READINESS_REPO_TOML).expect("registry");
        std::fs::write(root.join("docs/onboarding/specrepo.md"), "# preflight\n").expect("doc");
        std::fs::write(root.join("images/runner-rust/Dockerfile"), "FROM rust:1\n")
            .expect("dockerfile");
        // Baseline pinned BELOW current (docs axis missing at pin time).
        std::fs::write(
            root.join("eval/readiness.json"),
            r#"{"pinned_at":"2026-12-16T00:00:00Z","repos":{"specrepo":{"points":3,"axes":{"checks":true,"required_checks":true,"runner":true,"docs":false}}}}"#,
        )
        .expect("baseline");
        let mut buf = Vec::new();
        let code = cmd_readiness(true, Some(root.join("config/repos.toml")), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(code, 0, "improvement is not a failure: {text}");
        assert!(
            text.contains("IMPROVED specrepo 4/4 > pinned 3/4"),
            "improved line missing: {text}"
        );
        assert!(text.contains("re-pin"), "re-pin hint missing: {text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `factory status` carries the P2.8 readiness lines: one per
    /// registered repo, current vs pinned, the DEGRADED flag + lost axis
    /// when below baseline, the pin hint when nothing is pinned.
    /// Display-only — the same board that prints OVERHEAD-ALERT prints
    /// readiness. SPEC_REPO_TOML's specrepo: checks ✓, required_checks ✗
    /// (empty), + the fixture's doc + Dockerfile = 3/4 current.
    #[test]
    fn cmd_status_prints_readiness_lines_with_the_degraded_flag() {
        let _env = env_guard();
        let root = readiness_fixture("status");
        let reg_path = root.join("config/repos.toml");
        let db_path = root.join("status.sqlite3");
        std::fs::write(&reg_path, SPEC_REPO_TOML).expect("registry");
        std::fs::write(root.join("docs/onboarding/specrepo.md"), "# preflight\n").expect("doc");
        std::fs::write(root.join("images/runner-rust/Dockerfile"), "FROM rust:1\n")
            .expect("dockerfile");
        std::env::set_var("FACTORY_CONFIG", &reg_path);
        let store = Store::open(&db_path).expect("open temp store");
        store
            .create_task("readiness probe", "specrepo")
            .expect("create");
        drop(store);
        // No baseline yet: the pin hint.
        let mut buf = Vec::new();
        cmd_status(Some(db_path.clone()), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains("readiness: specrepo 3/4 (no pinned baseline — factory readiness)"),
            "no-baseline readiness line missing: {text}"
        );
        // Baseline pinned above current (4/4): DEGRADED + the lost axis.
        std::fs::write(
            root.join("eval/readiness.json"),
            r#"{"pinned_at":"2026-12-16T00:00:00Z","repos":{"specrepo":{"points":4,"axes":{"checks":true,"required_checks":true,"runner":true,"docs":true}}}}"#,
        )
        .expect("baseline");
        let mut buf = Vec::new();
        cmd_status(Some(db_path.clone()), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains(
                "readiness: specrepo 3/4 (pinned 4/4) DEGRADED — missing: required_checks"
            ),
            "degraded readiness line missing: {text}"
        );
        std::env::remove_var("FACTORY_CONFIG");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The fact-root refinement: an explicit `--config` (or $FACTORY_CONFIG)
    /// names the clone to score, so its grandparent is the root EVEN WHEN a
    /// different `is_factory` checkout exists — the eval gate's REPO_ROOT
    /// mount and every `--config` pin depend on this. With no explicit
    /// registry (the daemon case), the is_factory checkout wins instead.
    #[test]
    fn fact_root_prefers_the_named_config_clone_over_a_second_checkout() {
        let _env = env_guard();
        std::env::remove_var("FACTORY_CONFIG");
        // Two temp roots: the is_factory checkout, and the clone we point
        // --config at.
        let checkout = readiness_fixture("factroot-checkout");
        let clone = readiness_fixture("factroot-clone");
        // A registry whose is_factory entry points at the checkout dir.
        let reg = READINESS_REPO_TOML.replace(
            "checkout = \"/src/SpecRepo\"",
            &format!("checkout = \"{}\"\nis_factory = true", checkout.display()),
        );
        std::fs::write(clone.join("config/repos.toml"), &reg).expect("registry");
        let repos = parse_registry(&reg).expect("registry parses");
        // Explicit --config: the config's grandparent (the clone) wins.
        assert_eq!(
            fact_root(&repos, Some(clone.join("config/repos.toml").as_path())),
            Some(clone.clone())
        );
        // No explicit registry: the is_factory checkout wins (daemon case).
        assert_eq!(fact_root(&repos, None), Some(checkout.clone()));
        let _ = std::fs::remove_dir_all(&checkout);
        let _ = std::fs::remove_dir_all(&clone);
    }

    /// Seed a `Merged` row by walking the event chain — the same
    /// `store.record` steps the daemon's drive arms append.
    fn seed_merged_row(store: &Store, prompt: &str, repo: &str) -> u64 {
        let id = store.create_task(prompt, repo).unwrap();
        let steps = [
            TaskEvent::PlanningStarted {
                run_id: format!("p{id}"),
            },
            TaskEvent::PlanGenerated {
                plan_version_id: 1,
                hash: format!("h{id}"),
                tier: factory_core::tier::RiskTier::Tier2,
            },
            TaskEvent::PlanApproved {
                plan_version_id: 1,
                actor: "human".into(),
            },
            TaskEvent::WorktreeCreated {
                path: format!("/w{id}"),
            },
            TaskEvent::ImplementationStarted {
                run_id: format!("i{id}"),
            },
            TaskEvent::PrCreated {
                pr_number: 7,
                head_sha: "sha1".into(),
            },
            TaskEvent::CiStarted {
                head_sha: "sha1".into(),
            },
            TaskEvent::ReviewStarted {
                head_sha: "sha1".into(),
            },
            TaskEvent::FindingsConsolidated {
                head_sha: "sha1".into(),
                blocking: 0,
            },
            TaskEvent::Merged { sha: "sha1".into() },
        ];
        for (i, ev) in steps.iter().enumerate() {
            assert!(
                store.record(id, ev, &format!("merge-{id}-{i}")).unwrap(),
                "step {i}"
            );
        }
        id
    }

    /// The watcher's post-merge append (worker.rs `observe_merged_outcomes`
    /// shape): `OutcomeRegression` under the outcome dedup key + an
    /// `outcome_regression` escalation packet.
    fn seed_regression(store: &Store, id: u64, sha: &str, summary: &str) {
        assert!(
            store
                .record(
                    id,
                    &TaskEvent::OutcomeRegression {
                        observed_sha: sha.into(),
                        summary: summary.into(),
                        kind: Some(factory_core::event::OutcomeRegressionKind::FollowUpFix),
                    },
                    &factory_core::event::outcome_dedup_key(id, sha),
                )
                .unwrap(),
            "regression append"
        );
        store
            .write_escalation(id, "outcome_regression", summary)
            .unwrap();
    }

    /// Temp-store fixture pair for the follow-up tests (unique per call,
    /// same convention as the gate/takeover tests).
    fn followup_fixture(tag: &str) -> (PathBuf, PathBuf) {
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pid = std::process::id();
        let db_path = std::env::temp_dir().join(format!("factory-cli-{tag}-{pid}-{n}.sqlite3"));
        let reg_path = std::env::temp_dir().join(format!("factory-cli-{tag}-{pid}-{n}.toml"));
        let _ = std::fs::remove_file(&db_path);
        std::fs::write(&reg_path, FOLLOWUP_REPO_TOML).expect("write fixture registry");
        (db_path, reg_path)
    }

    /// `factory followup <task>` (gap 11's actuator): on a Merged row
    /// carrying outcome regressions it creates the follow-up task in the
    /// same repo — the prompt carries the original prompt and EVERY
    /// observation — and appends `FollowUpProposed` under dedup
    /// `followup:<task>`. Re-running prints the existing id and creates
    /// nothing (the `cmd_cancel` idempotence pattern).
    #[test]
    fn cmd_followup_creates_the_task_then_dedups() {
        let (db_path, reg_path) = followup_fixture("followup-act");
        let store = Store::open(&db_path).expect("open temp store");
        let orig = seed_merged_row(&store, "the original prompt", "followrepo");
        seed_regression(&store, orig, "cafe1234", "reverted by follow-up commit");
        seed_regression(
            &store,
            orig,
            "beef5678",
            "CI regression on the touched files",
        );
        let before = store.all_tasks().unwrap().len();

        let mut buf = Vec::new();
        cmd_followup(
            Some(db_path.clone()),
            orig,
            Some(reg_path.clone()),
            &mut buf,
        );
        let text = String::from_utf8(buf).expect("utf8");
        // The proposal marker on the regressed row carries the new id,
        // under the plan's dedup key.
        let rec = store
            .replay(orig)
            .unwrap()
            .into_iter()
            .find(|r| matches!(r.event, TaskEvent::FollowUpProposed { .. }))
            .expect("FollowUpProposed on the regressed row");
        assert_eq!(rec.dedup_key, format!("followup:{orig}"));
        let proposed = match &rec.event {
            TaskEvent::FollowUpProposed { followup_task_id } => *followup_task_id,
            _ => unreachable!(),
        };
        assert_ne!(proposed, orig);
        assert!(
            text.contains(&format!("follow-up proposed as task {proposed}")),
            "{text}"
        );
        assert!(text.contains("factory approve"), "{text}");
        // The new row: same repo, plain `Received` (the daemon plans it).
        let row = store
            .all_tasks()
            .unwrap()
            .into_iter()
            .find(|r| r.id == proposed)
            .expect("new row");
        assert_eq!(row.repo, "followrepo");
        assert_eq!(row.state, TaskState::Received);
        // The drafted prompt: original prompt + every observation summary.
        let prompt = store.task_prompt(proposed).unwrap();
        assert!(prompt.contains("the original prompt"), "{prompt}");
        assert!(prompt.contains("reverted by follow-up commit"), "{prompt}");
        assert!(
            prompt.contains("CI regression on the touched files"),
            "{prompt}"
        );
        assert!(prompt.contains(&format!("task {orig}")), "{prompt}");
        // The regressed row stays Merged, terminal.
        assert_eq!(store.project(orig).unwrap().state, TaskState::Merged);

        // Idempotent re-run: the existing id, no second task.
        let mut buf = Vec::new();
        cmd_followup(
            Some(db_path.clone()),
            orig,
            Some(reg_path.clone()),
            &mut buf,
        );
        let text = String::from_utf8(buf).expect("utf8");
        assert!(
            text.contains(&format!(
                "task {orig}: follow-up already proposed as task {proposed}"
            )),
            "{text}"
        );
        assert_eq!(
            store.all_tasks().unwrap().len(),
            before + 1,
            "no second task"
        );
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
        let _ = std::fs::remove_file(&reg_path);
    }

    /// `factory followups`: the proposal list — the pending row gets its
    /// block (observations + drafted prompt + propose line); proposed,
    /// non-merged, and regression-free rows are excluded; an empty store
    /// prints the empty case.
    #[test]
    fn cmd_followups_lists_pending_proposals_only() {
        let (db_path, reg_path) = followup_fixture("followup-list");
        let store = Store::open(&db_path).expect("open temp store");
        // Empty store: the empty case.
        let mut buf = Vec::new();
        cmd_followups(Some(db_path.clone()), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        assert_eq!(text.trim(), "no pending follow-up proposals");
        // The pending row: merged + regressed, no proposal.
        let pending = seed_merged_row(&store, "pending prompt", "followrepo");
        seed_regression(&store, pending, "cafe1234", "reverted by follow-up commit");
        // Excluded: merged + regressed + ALREADY proposed.
        let proposed_row = seed_merged_row(&store, "proposed prompt", "followrepo");
        seed_regression(
            &store,
            proposed_row,
            "cafe1234",
            "reverted by follow-up commit",
        );
        store
            .record(
                proposed_row,
                &TaskEvent::FollowUpProposed {
                    followup_task_id: proposed_row + 100,
                },
                &format!("followup:{proposed_row}"),
            )
            .unwrap();
        // Excluded: merged, no regression.
        let clean = seed_merged_row(&store, "clean prompt", "followrepo");
        assert_eq!(store.project(clean).unwrap().state, TaskState::Merged);
        // Excluded: not merged.
        let received = store.create_task("plain prompt", "followrepo").unwrap();
        assert_eq!(store.project(received).unwrap().state, TaskState::Received);

        let mut buf = Vec::new();
        cmd_followups(Some(db_path.clone()), &mut buf);
        let text = String::from_utf8(buf).expect("utf8");
        // The pending row is listed with its observations and draft.
        assert!(
            text.contains(&format!(
                "task {pending} (followrepo): 1 outcome regression(s), no follow-up proposed"
            )),
            "{text}"
        );
        assert!(text.contains("reverted by follow-up commit"), "{text}");
        assert!(text.contains("Follow-up for task"), "{text}");
        assert!(text.contains("pending prompt"), "{text}");
        assert!(
            text.contains(&format!("propose: factory followup {pending}")),
            "{text}"
        );
        // The excluded rows render no block.
        assert!(!text.contains("proposed prompt"), "{text}");
        assert!(!text.contains("clean prompt"), "{text}");
        assert!(!text.contains("plain prompt"), "{text}");
        assert!(!text.contains("no pending follow-up proposals"), "{text}");
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
        let _ = std::fs::remove_file(&reg_path);
    }

    /// The refusal gates (nothing written on any path): unknown id; row
    /// not Merged; Merged without a regression; repo absent from the
    /// registry; the closed self-modification gate against the factory's
    /// own entry; plus the already-proposed verdict. `cmd_followup` dies
    /// on a refusal (process exit), so the cases are asserted at the
    /// `followup_gates` walk the command runs — the same discipline as
    /// the takeover tests.
    #[test]
    fn followup_refusals_write_nothing() {
        let (db_path, reg_path) = followup_fixture("followup-refuse");
        let store = Store::open(&db_path).expect("open temp store");
        let cfg = Some(reg_path.clone());
        // Fixture setup (these writes are setup, not the verb's).
        let received = store.create_task("plain", "followrepo").unwrap();
        let clean = seed_merged_row(&store, "clean prompt", "followrepo");
        let orphan = seed_merged_row(&store, "orphan prompt", "nosuchrepo");
        let factory_row = seed_merged_row(&store, "factory probe", "selfrepo");
        let regressed = seed_merged_row(&store, "regressed prompt", "followrepo");
        seed_regression(&store, regressed, "cafe1234", "reverted");
        let before = store.all_tasks().unwrap().len();

        // Unknown id.
        match followup_gates(&store, 999, cfg.clone()) {
            FollowupGate::Refuse(reason) => {
                assert!(reason.contains("no such task"), "{reason}")
            }
            other => panic!("expected refusal, got {other:?}"),
        }
        // Row not Merged.
        match followup_gates(&store, received, cfg.clone()) {
            FollowupGate::Refuse(reason) => {
                assert!(reason.contains("not Merged"), "{reason}")
            }
            other => panic!("expected refusal, got {other:?}"),
        }
        // Merged without a regression.
        match followup_gates(&store, clean, cfg.clone()) {
            FollowupGate::Refuse(reason) => {
                assert!(reason.contains("no outcome_regression"), "{reason}")
            }
            other => panic!("expected refusal, got {other:?}"),
        }
        // Repo absent from the registry.
        match followup_gates(&store, orphan, cfg.clone()) {
            FollowupGate::Refuse(reason) => {
                assert!(reason.contains("not in registry"), "{reason}")
            }
            other => panic!("expected refusal, got {other:?}"),
        }
        // The closed self-modification gate (factory entry, no [settings]).
        match followup_gates(&store, factory_row, cfg.clone()) {
            FollowupGate::Refuse(reason) => {
                assert!(reason.contains("self-modification gate"), "{reason}")
            }
            other => panic!("expected refusal, got {other:?}"),
        }
        // The happy gate still passes on the regressed row.
        match followup_gates(&store, regressed, cfg.clone()) {
            FollowupGate::Go(facts) => {
                assert_eq!(facts.repo, "followrepo");
                assert_eq!(facts.observations.len(), 1);
            }
            other => panic!("expected Go, got {other:?}"),
        }
        // Already proposed: the gate reports the existing id, no write.
        store
            .record(
                regressed,
                &TaskEvent::FollowUpProposed {
                    followup_task_id: 77,
                },
                &format!("followup:{regressed}"),
            )
            .unwrap();
        match followup_gates(&store, regressed, cfg.clone()) {
            FollowupGate::AlreadyProposed { followup_task_id } => {
                assert_eq!(followup_task_id, 77)
            }
            other => panic!("expected AlreadyProposed, got {other:?}"),
        }
        // No gate walk wrote a task (the marker record is an event row).
        assert_eq!(store.all_tasks().unwrap().len(), before);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
        let _ = std::fs::remove_file(&reg_path);
    }
}
