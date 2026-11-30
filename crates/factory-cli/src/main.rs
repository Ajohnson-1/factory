//! `factory` — the single human surface. Runs as a container against the
//! shared SQLite volume (the daemon owns the DB; writes here are append-only
//! events). Interactive flows (`run`, `answer`) stream over the mounted TTY.

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "factory", version, about = "poop factory: prompt in, reviewed CI-green PR out")]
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
    },
    /// Approve the pending plan version of a task (binds to its hash).
    Approve { task: u64 },
    /// Answer a pending agent question.
    Answer { task: u64, text: Option<String> },
    /// Tasks, states, and what is waiting on the human.
    Status,
    /// Stop all runs and park all tasks; --force signals runs immediately.
    Stop { #[arg(long)] force: bool },
    /// Freeze the agent, hand the branch to a human; resume hands it back.
    Takeover { task: u64 },
    /// Run the orchestrator worker loop (what the daemon container runs).
    Daemon,
}

fn main() {
    let cmd = Cli::parse().cmd;
    let name = match cmd {
        Command::Run { .. } => "run",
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
