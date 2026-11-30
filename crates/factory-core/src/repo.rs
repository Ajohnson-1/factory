//! The repo registry: per-repo facts the orchestrator needs to launch a task
//! (checkout, base branch, runner image, deterministic checks, protected
//! paths, env allowlist). `config/repos.toml` is the machine-readable twin of
//! `docs/onboarding/`. Parsing is strict — `deny_unknown_fields` turns a
//! typo'd key into a hard startup failure, never a silently defaulted knob
//! (security is mechanical: a misspelled `protected_paths` must not mean
//! "none").
//!
//! The registry file must be valid TOML 1.0: write `github` as an inline
//! table (`github = { owner = ..., repo = ... }`), not as a one-line header
//! with trailing key-values.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// GitHub coordinates. `ssh_url` is the push transport: the daemon pushes
/// with the deploy key, never a token URL, and never from task containers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubRepo {
    pub owner: String,
    pub repo: String,
}

impl GitHubRepo {
    pub fn ssh_url(&self) -> String {
        format!(
            "ssh://git@github.com/{}/{repo}.git",
            self.owner,
            repo = self.repo
        )
    }
}

/// Everything the factory knows about one repo. Field names are the TOML
/// wire format of `config/repos.toml`; renaming one is a config migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    /// CLI handle (`--repo discordmod`); unique within a registry.
    pub name: String,
    pub github: GitHubRepo,
    /// Repo checkout as seen inside the daemon container.
    pub checkout: PathBuf,
    pub base_branch: String,
    /// Image task containers run in; carries the full toolchain.
    pub runner_image: String,
    /// Shell commands run in the worktree container; ALL must pass pre-PR.
    pub checks: Vec<String>,
    /// Globs a PR may not touch without explicit plan declaration (8A).
    pub protected_paths: Vec<String>,
    /// The only env names that may reach a task container (11A).
    pub env_allowlist: Vec<String>,
    /// Parent dir for per-task git worktrees.
    pub worktrees_root: PathBuf,
}

/// The document shape: `{ repos = [ ... ] }`, written as `[[repos]]` table
/// arrays. Strictness lives on `RepoConfig`; the wrapper is just the key.
#[derive(Debug, Serialize, Deserialize)]
struct Registry {
    repos: Vec<RepoConfig>,
}

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("invalid repo registry: {0}")]
    Parse(String),
}

/// Parses the whole registry; one bad entry fails the load (partial configs
/// mean half-enforced policy).
pub fn parse_registry(text: &str) -> Result<Vec<RepoConfig>, RegistryError> {
    toml::from_str::<Registry>(text)
        .map(|reg| reg.repos)
        .map_err(|e| RegistryError::Parse(e.to_string()))
}

/// Lookup by name. Linear: registries are a handful of repos, not an index
/// problem.
pub fn find<'a>(repos: &'a [RepoConfig], name: &str) -> Option<&'a RepoConfig> {
    repos.iter().find(|r| r.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact registry example from the contract (config/repos.toml), in
    /// TOML 1.0 form: the contract's one-line `[repos.github] owner = ...`
    /// shorthand is not valid TOML (headers take no inline key-values, and
    /// keys after a header bind to that sub-table), so `github` is written as
    /// the inline table the contract's `{ repos = [ {...} ] }` shape implies.
    /// Field names and the `[[repos]]` array shape are unchanged.
    const EXAMPLE: &str = r#"
[[repos]]
name = "discordmod"
github = { owner = "Ajohnson-1", repo = "DiscordMod" }
checkout = "/repos/DiscordMod"
base_branch = "master"
runner_image = "factory-runner-rust:local"
checks = ["cargo fmt --all -- --check", "cargo clippy --workspace --all-targets -- -D warnings", "cargo test --workspace --all-targets"]
protected_paths = [".github/workflows/**", "Dockerfile", "Makefile", "deploy/**", "providers/**", "AGENT.MD", "scripts/check_floorplan.py"]
env_allowlist = ["PATH", "HOME", "CARGO_TARGET_DIR", "GIT_TERMINAL_PROMPT"]
worktrees_root = "/worktrees"
"#;

    fn example() -> RepoConfig {
        RepoConfig {
            name: "discordmod".into(),
            github: GitHubRepo {
                owner: "Ajohnson-1".into(),
                repo: "DiscordMod".into(),
            },
            checkout: "/repos/DiscordMod".into(),
            base_branch: "master".into(),
            runner_image: "factory-runner-rust:local".into(),
            checks: [
                "cargo fmt --all -- --check",
                "cargo clippy --workspace --all-targets -- -D warnings",
                "cargo test --workspace --all-targets",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            protected_paths: [
                ".github/workflows/**",
                "Dockerfile",
                "Makefile",
                "deploy/**",
                "providers/**",
                "AGENT.MD",
                "scripts/check_floorplan.py",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            env_allowlist: ["PATH", "HOME", "CARGO_TARGET_DIR", "GIT_TERMINAL_PROMPT"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            worktrees_root: "/worktrees".into(),
        }
    }

    #[test]
    fn parses_the_onboarding_registry_example() {
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(repos, vec![example()]);
    }

    #[test]
    fn registry_roundtrips_through_toml() {
        let text = toml::to_string(&Registry {
            repos: vec![example()],
        })
        .expect("registry serializes");
        assert_eq!(
            parse_registry(&text).expect("registry re-parses"),
            vec![example()]
        );
    }

    #[test]
    fn parses_the_shipped_registry_file() {
        // Pinned verbatim against config/repos.toml: the runtime file must
        // load, or the flow dies at startup.
        const SHIPPED: &str = r#"# Repo registry — the orchestrator's per-repo policy. Outside every worktree,
# so a task cannot edit the policy that judges it (docs/specs/11A §2).
# Commands run inside the runner container against /work (the task worktree).

[[repos]]
name = "discordmod"
checkout = "/home/factory/DiscordMod"
base_branch = "master"
runner_image = "factory-runner-rust:local"
worktrees_root = "/home/factory/factory-worktrees"
checks = [
  "cargo fmt --all -- --check",
  "cargo clippy --workspace --all-targets -- -D warnings",
  "cargo test --workspace --all-targets",
]
protected_paths = [
  ".github/workflows/**",
  "Dockerfile",
  "Makefile",
  "deploy/**",
  "providers/**",
  "AGENT.MD",
  "scripts/check_floorplan.py",
]
env_allowlist = ["PATH", "HOME", "CARGO_TARGET_DIR", "GIT_TERMINAL_PROMPT", "PI_CODING_AGENT_DIR"]

[repos.github]
owner = "Ajohnson-1"
repo = "DiscordMod"
"#;
        let repos = parse_registry(SHIPPED).expect("shipped registry parses");
        let cfg = find(&repos, "discordmod").expect("discordmod is registered");
        assert_eq!(cfg.github.owner, "Ajohnson-1");
        assert_eq!(cfg.github.repo, "DiscordMod");
        assert_eq!(cfg.checks.len(), 3);
        assert_eq!(cfg.protected_paths.len(), 7);
        assert_eq!(
            cfg.worktrees_root,
            PathBuf::from("/home/factory/factory-worktrees")
        );
    }

    #[test]
    fn unknown_fields_are_rejected_not_ignored() {
        // A typo'd policy key (or an invented one) must fail the load, not
        // silently drop enforcement.
        let text = EXAMPLE.replace(
            "worktrees_root = \"/worktrees\"",
            "worktreez_root = \"/worktrees\"",
        );
        let err = parse_registry(&text).expect_err("typo must fail");
        assert!(err.to_string().contains("worktreez_root"), "{err}");
    }

    #[test]
    fn find_hits_by_name_and_misses_otherwise() {
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert_eq!(find(&repos, "discordmod"), Some(&example()));
        assert_eq!(find(&repos, "nope"), None);
    }

    #[test]
    fn ssh_url_is_the_deploy_key_transport() {
        let repo = GitHubRepo {
            owner: "Ajohnson-1".into(),
            repo: "DiscordMod".into(),
        };
        assert_eq!(
            repo.ssh_url(),
            "ssh://git@github.com/Ajohnson-1/DiscordMod.git"
        );
    }
}
