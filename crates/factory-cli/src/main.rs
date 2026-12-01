//! `factory` — the single human surface. Runs as a container against the
//! shared SQLite volume (the daemon owns the DB; writes here are append-only
//! events). Interactive flows (`run`, `answer`) stream over the mounted TTY.

use std::io::{self, Write};
use std::path::PathBuf;

use chrono::Utc;
use clap::{Parser, Subcommand};
use factory_agent::OmpAdapter;
use factory_core::event::TaskEvent;
use factory_core::finding::FindingClass;
use factory_core::repo::{find, parse_registry, RepoConfig};
use factory_core::state::TaskState;
use factory_exec::DockerSandbox;
use factory_github::GitHub;
use factory_orchestrator::flow::{run_task, Deps};
use factory_orchestrator::worker::Worker;
use factory_store::{Store, StoreError, TaskRow};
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
    /// Human override on a review finding (8A §2 false-positive call).
    Finding {
        /// Findings row id (the number the review digest prints).
        id: i64,
        #[command(subcommand)]
        verdict: FindingVerdict,
    },
    /// Tasks, states, and what is waiting on the human.
    Status,
    /// Stop all runs and park all tasks; --force signals runs immediately.
    Stop {
        #[arg(long)]
        force: bool,
    },
    /// Freeze the agent, hand the branch to a human; resume hands it back.
    Takeover { task: u64 },
    /// Run the orchestrator worker loop (what the daemon container runs).
    Daemon,
}

/// The human verdict a `finding` override records; `false-positive` is the
/// only override that removes a finding from the gate (8A §2).
#[derive(Subcommand)]
enum FindingVerdict {
    /// Reclassify as false positive: stops blocking and leaves the fix
    /// batch; the row stays for reviewer-accuracy scoring.
    FalsePositive,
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

/// Registry knob ladder (`pick`), read and parsed; every failure dies.
fn load_registry(config: Option<PathBuf>) -> Vec<RepoConfig> {
    let config_path = pick(
        config,
        "FACTORY_CONFIG",
        &["/opt/factory/config/repos.toml", "config/repos.toml"],
    );
    let text = match std::fs::read_to_string(&config_path) {
        Ok(t) => t,
        Err(e) => die(format!(
            "cannot read registry {}: {e}",
            config_path.display()
        )),
    };
    match parse_registry(&text) {
        Ok(r) => r,
        Err(e) => die(format!("registry {}: {e}", config_path.display())),
    }
}

/// Token file if one exists on the knob ladder, else the env token.
fn resolve_gh(token_file: Option<PathBuf>) -> GitHub {
    if let Some(tf) = pick_option_exists(
        token_file,
        "FACTORY_TOKEN_FILE",
        &["/run/secrets/github_token"],
    ) {
        match GitHub::from_token_file(&tf) {
            Ok(g) => g,
            Err(e) => die(format!("token file {}: {e}", tf.display())),
        }
    } else if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        GitHub::from_token(token)
    } else {
        die("no GitHub token: pass --token-file or set GITHUB_TOKEN".into());
    }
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
    let repos = load_registry(config);
    let cfg = match find(&repos, repo) {
        Some(c) => c,
        None => die(format!(
            "repo {repo:?} not in registry (have: {:?})",
            repos.iter().map(|r| &r.name).collect::<Vec<_>>()
        )),
    };
    let gh = resolve_gh(token_file);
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
    let mut deps = Deps {
        store,
        task_id,
        omp: OmpAdapter::new(DockerSandbox, traces_dir.clone()),
        gh,
        ssh_key,
        known_hosts,
        prompts_dir,
        traces_dir,
    };
    match run_task(cfg, prompt, &mut deps, &mut io::stdout()) {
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

fn cmd_approve(db: Option<PathBuf>, task: u64) {
    let store = open_store(db);
    let approved = match store.approve_plan(task, "human") {
        Ok(a) => a,
        Err(e) => die(format!("task {task}: {e}")),
    };
    if approved {
        let hash = match store.latest_plan_version(task) {
            Ok(Some(p)) => p.hash,
            Ok(None) => die(format!("task {task}: approved but no plan version stored")),
            Err(e) => die(format!("task {task}: {e}")),
        };
        println!("task {task}: plan approved — bound to hash {hash}");
    } else {
        println!("task {task}: nothing pending");
    }
}

fn cmd_answer(db: Option<PathBuf>, task: u64, _text: Option<String>) {
    let store = open_store(db);
    let dedup = format!("answer:{task}:{}", Utc::now().to_rfc3339());
    match store.record(
        task,
        &TaskEvent::Answered {
            actor: "human".into(),
        },
        &dedup,
    ) {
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
    let acked = match store.ack_security_escalations(task, "human") {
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

fn cmd_finding(db: Option<PathBuf>, id: i64) {
    let store = open_store(db);
    let done = match store.reclassify_finding(id, FindingClass::FalsePositive, "human") {
        Ok(d) => d,
        Err(e) => die(format!("finding {id}: {e}")),
    };
    if done {
        println!("finding {id}: reclassified as false positive — gate inputs updated");
    } else {
        println!("no such finding: {id}");
    }
}

fn cmd_status(db: Option<PathBuf>) {
    let store = open_store(db);
    let rows = match store.all_tasks() {
        Ok(r) => r,
        Err(e) => die(format!("cannot read tasks: {e}")),
    };
    if rows.is_empty() {
        println!("no tasks");
        return;
    }
    // The gate block needs each repo's required checks + reviewer roster;
    // loaded once, and an unregistered repo just skips those lines.
    let repos = load_registry(None);
    println!(
        "{:<4} {:<20} {:<20} {:<5} {:<24} {:<25} pr",
        "id", "repo", "state", "tier", "lease", "expires"
    );
    for row in rows {
        let anomaly = match store.verify_projection(row.id) {
            Ok(true) => "",
            Ok(false) => "  ANOMALY(stored != replay)",
            Err(e) => die(format!("task {}: {e}", row.id)),
        };
        // TaskState is a unit-variant enum with no Display; Debug is the
        // one-word name, which is what the table wants.
        println!(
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
                println!("    | {line}");
            }
        }
        let head = match store.latest_head(row.id) {
            Ok(h) => h,
            Err(e) => die(format!("task {}: {e}", row.id)),
        };
        if let Some((_pr, sha)) = head {
            print_gate(&store, &repos, &row, &sha, &mut io::stdout());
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
                .map(|f| f.name.as_str())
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

fn cmd_takeover(task: u64) {
    let _ = task;
    println!(
        "factory v{}: `takeover` parsed; store/orchestrator wiring lands in Milestone 1-2 (RewritePlan.md §6)",
        env!("CARGO_PKG_VERSION")
    );
}

fn cmd_daemon(db: Option<PathBuf>) {
    let repos = load_registry(None);
    let gh = resolve_gh(None);
    let (ssh_key, known_hosts) = ssh_paths(None, None);
    let store = open_store(db);
    let worker = match Worker::new(repos, store, gh, ssh_key, known_hosts) {
        Ok(w) => w,
        Err(e) => die(format!("worker: {e}")),
    };
    if let Err(e) = worker.run_forever(&mut io::stdout()) {
        die(format!("worker: {e}"));
    }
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
        Command::Approve { task } => cmd_approve(cli.db, task),
        Command::Answer { task, text } => cmd_answer(cli.db, task, text),
        Command::Escalate { task, abandon } => cmd_escalate(cli.db, task, abandon),
        Command::Ack { task } => cmd_ack(cli.db, task),
        Command::Finding { id, verdict } => {
            let FindingVerdict::FalsePositive = verdict;
            cmd_finding(cli.db, id)
        }
        Command::Status => cmd_status(cli.db),
        Command::Stop { force } => cmd_stop(cli.db, force),
        Command::Takeover { task } => cmd_takeover(task),
        Command::Daemon => cmd_daemon(cli.db),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_prefers_flag_then_env_then_existing_then_default() {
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
            checks: vec!["cargo test --workspace".into()],
            protected_paths: vec![],
            env_allowlist: vec!["PATH".into()],
            worktrees_root: "/worktrees".into(),
            required_checks: vec!["fmt".into(), "clippy".into(), "test".into()],
            ci_repro: vec![],
            reviewers: vec!["correctness".into(), "security".into()],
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
}
