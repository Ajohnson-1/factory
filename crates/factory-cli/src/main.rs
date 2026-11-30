//! `factory` — the single human surface. Runs as a container against the
//! shared SQLite volume (the daemon owns the DB; writes here are append-only
//! events). Interactive flows (`run`, `answer`) stream over the mounted TTY.

use std::io;
use std::path::PathBuf;

use chrono::Utc;
use clap::{Parser, Subcommand};
use factory_agent::OmpAdapter;
use factory_core::repo::{find, parse_registry};
use factory_exec::DockerSandbox;
use factory_github::GitHub;
use factory_orchestrator::flow::{run_task, Deps};
use factory_store::MemoryLog;

#[derive(Parser)]
#[command(
    name = "factory",
    version,
    about = "poop factory: prompt in, reviewed CI-green PR out"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Submit a task; plan questions and approval happen in this terminal.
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
    eprintln!("factory run: {msg}");
    std::process::exit(2);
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
) -> ! {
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
    let repos = match parse_registry(&text) {
        Ok(r) => r,
        Err(e) => die(format!("registry {}: {e}", config_path.display())),
    };
    let cfg = match find(&repos, repo) {
        Some(c) => c,
        None => die(format!(
            "repo {repo:?} not in registry (have: {:?})",
            repos.iter().map(|r| &r.name).collect::<Vec<_>>()
        )),
    };

    let gh = if let Some(tf) = pick_option_exists(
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
    };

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

    let task_id = Utc::now().timestamp() as u64;
    let mut deps = Deps {
        log: MemoryLog::new(task_id),
        omp: OmpAdapter::new(DockerSandbox, traces_dir.clone()),
        gh,
        ssh_key,
        known_hosts,
        prompts_dir,
        traces_dir,
    };
    match run_task(cfg, prompt, &mut deps, &mut io::stdout()) {
        Ok(outcome) => {
            println!("task {task_id} finished in state {:?}", outcome.state);
            println!("plan hash: {}", outcome.plan_hash);
            if outcome.state == factory_core::state::TaskState::PrOpen {
                println!("PR: {}", outcome.pr_url);
                std::process::exit(0);
            }
            std::process::exit(2);
        }
        Err(e) => die(format!("flow aborted: {e}")),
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
    let cmd = Cli::parse().cmd;
    let name: &str = match &cmd {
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
            prompt,
            repo,
            config.clone(),
            token_file.clone(),
            deploy_key.clone(),
            known_hosts.clone(),
            prompts_dir.clone(),
            traces_dir.clone(),
        ),
        Command::Approve { .. } => "approve",
        Command::Answer { .. } => "answer",
        Command::Status => "status",
        Command::Stop { .. } => "stop",
        Command::Takeover { .. } => "takeover",
        Command::Daemon => "daemon",
    };
    println!(
        "factory v{}: `{name}` parsed; store/orchestrator wiring lands in Milestone 1-2 (RewritePlan.md §6)",
        env!("CARGO_PKG_VERSION")
    );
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
        let parsed = <Cli as clap::Parser>::try_parse_from([
            "factory",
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
        ]);
        match parsed.expect("parses").cmd {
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
}
