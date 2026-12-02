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

use std::path::{Path, PathBuf};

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

/// GitHub Actions reproduction command for a check the local `checks`
/// cannot run (the CI-fix packet tells the implementer how to reproduce
/// the red check without leaving the container, 8A §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRepro {
    pub name: String,
    pub command: String,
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
    /// GitHub check-run names that must be green for the head (8A §3).
    pub required_checks: Vec<String>,
    /// GitHub Actions reproduction commands for checks the local `checks`
    /// cannot run (CI-fix packet content). Empty vec allowed:
    /// `#[serde(default)]` IS permitted here because absence removes
    /// capability, not enforcement.
    #[serde(default)]
    pub ci_repro: Vec<CheckRepro>,
    /// Required reviewer roles, in tier priority order: names
    /// "correctness" | "security". Tier 1 runs only the first; tier 2/3
    /// run all (8A §6 gates).
    pub reviewers: Vec<String>,
    /// Declared build registries, `host[:port]`: the egress firewall opens
    /// exactly these for cargo fetches under a networked policy (11A §2
    /// Network row — "the repo's declared registries", M4). NO
    /// `#[serde(default)]`: a registry that builds must carry the field
    /// explicitly (its entries are pinned in the registry file); absence is
    /// a startup failure, never a silent empty allowlist that quietly
    /// changes which fetches succeed.
    pub registries: Vec<String>,
    /// Registry-declared extra egress destinations for the `Allowlisted`
    /// policy (11A §2: adding one is a `config/repos.toml` policy change,
    /// never an agent decision). Explicit like `registries`: an empty list
    /// is a declaration, a missing key is a typo.
    pub egress_allow: Vec<String>,
    /// Secret NAMES whose values redaction strips from traces (11A §6):
    /// names live in the registry (public), values are resolved from the
    /// daemon env at launch. Explicit like the other two — the inventory
    /// is enforced per repo, not defaulted.
    pub secrets: Vec<String>,
    /// The ssh deploy key this repo's fetches/pushes authenticate with,
    /// as seen INSIDE the daemon container (M4-review defect 9: the key
    /// was a daemon-global `/run/secrets/discordmod_deploy_key`, so adding
    /// a second repo meant its pushes carried the wrong key). Path-identical
    /// convention like `checkout`: the host file is bind-mounted to the
    /// same path. Absence = the daemon's default key (the key
    /// `Worker::new` is constructed with); existing registries stay
    /// byte-compatible.
    #[serde(default)]
    pub deploy_key: Option<PathBuf>,
    /// Marks the factory repo's own registry entry: tasks against it are
    /// self-modification and run only while the global
    /// [`Settings::self_modification`] gate is raised (11A §2: the factory
    /// is "a registry entry like any other", with a mechanical exception).
    /// `#[serde(default)]` IS permitted: absence removes the marker (this
    /// is not the factory), never enforcement.
    #[serde(default)]
    pub is_factory: bool,
}

impl RepoConfig {
    /// The deploy key this repo's git-over-ssh traffic authenticates with:
    /// the registry's per-repo `deploy_key` when set, the daemon default
    /// otherwise (M4-review defect 9: one daemon-global key cannot serve
    /// two repos; `ssh -i` + `IdentitiesOnly=yes` picks the identity
    /// per fetch/push, so this is the only choice point).
    pub fn deploy_key_or<'a>(&'a self, default_key: &'a Path) -> &'a Path {
        self.deploy_key.as_deref().unwrap_or(default_key)
    }

    /// The PR-body pre-merge checklist (round-2 item 10): the repo's own
    /// gate names, never a hardcoded list from another repo. The
    /// `required_checks` display names are the gates GitHub actually
    /// blocks a merge on (8A §3); a repo that pins none falls back to its
    /// local `checks` command strings, which are the gates the daemon
    /// actually ran. DiscordMod's checklist was baked into `pr_body` as
    /// prose; on factory PRs it promised floorplan checks that do not
    /// exist here (factory AGENTS.md has no §9/§10).
    pub fn pr_checklist(&self) -> Vec<String> {
        if self.required_checks.is_empty() {
            self.checks.clone()
        } else {
            self.required_checks.clone()
        }
    }
}

/// Daemon-wide gates, the optional top-level `[settings]` table of
/// `config/repos.toml`. Strict like the repos: an invented key inside the
/// table is a parse failure; a typo'd or malformed gate reads as closed
/// ([`load_settings`]), never as an open one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The self-modification gate (11A §2 factory-is-a-repo row): with
    /// `false`, a task may not launch against the entry marked
    /// `is_factory`. `schedulable` refuses it mechanically; the flag is
    /// flipped to true only by the human-approved exit-run commit that
    /// proves the factory end-to-end, never by a task itself.
    pub self_modification: bool,
}

/// The document shape: `{ repos = [ ... ], settings = {...}? }`, written as
/// `[[repos]]` table arrays plus the optional top-level `[settings]` table
/// (M4). Strictness lives on `RepoConfig`/`Settings`; the wrapper is keys.
#[derive(Debug, Serialize, Deserialize)]
struct Registry {
    repos: Vec<RepoConfig>,
    /// Optional: a registry written before M4 carries no `[settings]`, and
    /// absence means every gate closed (see [`load_settings`]).
    #[serde(default)]
    settings: Option<Settings>,
}

/// The lenient read of [`load_settings`]: only `settings` is deserialized,
/// so the settings gate can be read from a document whose `repos` entries
/// are judged separately (and from text that has no `repos` at all). No
/// `deny_unknown_fields` here: the rest of the document is not this read's
/// business.
#[derive(Deserialize)]
struct SettingsDoc {
    #[serde(default)]
    settings: Option<Settings>,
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

/// Reads the daemon-wide [`Settings`] from the same registry text, with the
/// M4 gate semantics: a missing `[settings]` table — or a malformed one
/// (missing key, wrong type, invented key: the strict inner read fails) —
/// reads as EVERY GATE CLOSED (`self_modification: false`). Absence is
/// never permission (11A §2: the factory-as-repo exception must be raised
/// explicitly, by a human commit, never by omission).
pub fn load_settings(text: &str) -> Settings {
    toml::from_str::<SettingsDoc>(text)
        .ok()
        .and_then(|doc| doc.settings)
        .unwrap_or(Settings {
            self_modification: false,
        })
}

/// The self-modification gate (11A §2 factory-is-a-repo row): a task may be
/// scheduled against `cfg` unless it targets the factory's own registry
/// entry while the [`Settings::self_modification`] flag is down. Err's
/// string is operator-facing (the worker/cli print it verbatim as the
/// refusal reason). Everything else is schedulable — this gate is the ONLY
/// thing this function judges.
pub fn schedulable(settings: &Settings, cfg: &RepoConfig) -> Result<(), String> {
    if cfg.is_factory && !settings.self_modification {
        return Err(format!(
            "self-modification gate: {} is the factory's own registry entry and [settings] self_modification = false; a task may not drive the factory against itself until a human raises the flag (11A §2)",
            cfg.name
        ));
    }
    Ok(())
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
required_checks = [
  "floorplan matches the code (AGENT.MD §10)",
  "PR details embed images (AGENT.MD §9)",
  "fmt + clippy + test",
]
ci_repro = [
  { name = "floorplan matches the code (AGENT.MD §10)", command = "python3 scripts/check_floorplan.py" },
]
reviewers = ["correctness", "security"]
registries = ["crates.io", "static.crates.io"]
egress_allow = []
secrets = ["DISCORD_BOT_TOKEN", "DISCORD_LOGIN_CLIENT_SECRET", "PROVIDER_OPENAI_API_KEY", "PROVIDER_LAYA_API_KEY", "PROVIDER_SUSHI_API_KEY", "ADMIN_SEED_TOKEN"]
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
            required_checks: [
                "floorplan matches the code (AGENT.MD §10)",
                "PR details embed images (AGENT.MD §9)",
                "fmt + clippy + test",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            ci_repro: vec![CheckRepro {
                name: "floorplan matches the code (AGENT.MD §10)".into(),
                command: "python3 scripts/check_floorplan.py".into(),
            }],
            reviewers: ["correctness".to_string(), "security".to_string()].to_vec(),
            registries: ["crates.io".to_string(), "static.crates.io".to_string()].to_vec(),
            egress_allow: vec![],
            secrets: [
                "DISCORD_BOT_TOKEN",
                "DISCORD_LOGIN_CLIENT_SECRET",
                "PROVIDER_OPENAI_API_KEY",
                "PROVIDER_LAYA_API_KEY",
                "PROVIDER_SUSHI_API_KEY",
                "ADMIN_SEED_TOKEN",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            deploy_key: None,
            is_factory: false,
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
            settings: None,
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

# Daemon-wide gates (11A §2). self_modification = false refuses any task
# against the entry marked is_factory: true; it flipped to true in the
# M4 exit-run commit that proved the factory's sandbox, egress, token,
# protected-path, and redaction enforcement live (2026-12-01).
[settings]
self_modification = true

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
required_checks = [
  "floorplan matches the code (AGENT.MD §10)",
  "PR details embed images (AGENT.MD §9)",
  "fmt + clippy + test",
]
ci_repro = [
  { name = "floorplan matches the code (AGENT.MD §10)", command = "python3 scripts/check_floorplan.py" },
]
reviewers = ["correctness", "security"]
# M4 egress + redaction inventory (11A §2/§6): the build registries the
# firewall opens for cargo, extra Allowlisted destinations (none today), and
# the secret NAMES whose values are redacted from traces (values stay
# outside this file — docs/onboarding/discordmod.md §5).
registries = ["crates.io", "static.crates.io"]
egress_allow = []
secrets = [
  "DISCORD_BOT_TOKEN",
  "DISCORD_LOGIN_CLIENT_SECRET",
  "PROVIDER_OPENAI_API_KEY",
  "PROVIDER_LAYA_API_KEY",
  "PROVIDER_SUSHI_API_KEY",
  "ADMIN_SEED_TOKEN",
]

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
        assert_eq!(cfg.required_checks.len(), 3);
        assert_eq!(
            cfg.ci_repro,
            vec![CheckRepro {
                name: "floorplan matches the code (AGENT.MD §10)".into(),
                command: "python3 scripts/check_floorplan.py".into(),
            }]
        );
        assert_eq!(cfg.reviewers, vec!["correctness", "security"]);
        assert_eq!(
            cfg.worktrees_root,
            PathBuf::from("/home/factory/factory-worktrees")
        );
        // M4 fields are pinned to the contract values: the cargo fetches
        // the firewall may open, no extra Allowlisted destinations, and the
        // trace-redaction secret inventory (11A §2/§6).
        assert_eq!(cfg.registries, vec!["crates.io", "static.crates.io"]);
        assert!(cfg.egress_allow.is_empty());
        assert_eq!(
            cfg.secrets,
            vec![
                "DISCORD_BOT_TOKEN",
                "DISCORD_LOGIN_CLIENT_SECRET",
                "PROVIDER_OPENAI_API_KEY",
                "PROVIDER_LAYA_API_KEY",
                "PROVIDER_SUSHI_API_KEY",
                "ADMIN_SEED_TOKEN",
            ]
        );
        // discordmod is not the factory; the gate is RAISED: the M4 exit-run
        // commit flipped self_modification (11A §7 — only after the full
        // enforcement stack was proven live).
        assert!(!cfg.is_factory);
        assert!(load_settings(SHIPPED).self_modification);
    }

    #[test]
    fn shipped_file_carries_the_factory_entry_bootstrap() {
        // M4-review defect 9 + 13A §3: the live config/repos.toml carries
        // the factory's own entry, and THE SAME FILE declares its
        // protection (the bootstrap is a human commit; protection exists
        // before any self-modification PR can). Read from disk so the
        // runtime file, not a fixture copy, is what the daemon loads.
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config/repos.toml"
        ))
        .expect("the shipped registry file loads");
        let repos = parse_registry(&text).expect("live registry parses");
        let cfg = find(&repos, "factory").expect("factory is registered");
        assert!(cfg.is_factory, "the entry is marked as the factory");
        assert_eq!(cfg.github.owner, "Ajohnson-1");
        assert_eq!(cfg.github.repo, "factory");
        assert_eq!(cfg.base_branch, "master");
        assert_eq!(cfg.checks.len(), 3, "fmt + clippy + test");
        assert!(
            cfg.protected_paths
                .contains(&"config/repos.toml".to_string()),
            "the rule set protects the registry itself (13A §2)"
        );
        assert!(
            cfg.protected_paths
                .contains(&"crates/factory-core/**".to_string()),
            "the state machine is protected",
        );
        assert!(
            cfg.protected_paths
                .contains(&".github/workflows/**".to_string()),
            "the CI judge workflow is protected",
        );
        assert_eq!(cfg.required_checks, vec!["policy-recheck".to_string()]);
        assert_eq!(cfg.reviewers, vec!["correctness", "security"]);
        // Round-2 item 9: the factory protects the file that DEFINES the
        // gate commands and the image the sandbox is built from, and the
        // self-modification targets stay deliberately unprotected.
        assert!(
            cfg.protected_paths.contains(&"Makefile".to_string()),
            "the gate-commands file is protected (round-2 item 9)"
        );
        assert!(
            cfg.protected_paths.contains(&"Dockerfile".to_string()),
            "the sandbox-image file is protected (round-2 item 9)"
        );
        for self_edit in ["AGENTS.md", "review-guide"] {
            assert!(
                !cfg.protected_paths.iter().any(|p| p.contains(self_edit)),
                "{self_edit} is a self-modification target, left unprotected per 13A §6"
            );
        }
        assert_eq!(
            cfg.deploy_key,
            Some(PathBuf::from("/run/secrets/github_deploy_key_factory")),
            "the factory entry pins its own deploy key (defect 9)"
        );
        // Per-repo identity selection (RepoConfig::deploy_key_or): set wins,
        // absent falls back to the daemon default.
        assert_eq!(
            cfg.deploy_key_or(Path::new("/run/secrets/discordmod_deploy_key")),
            Path::new("/run/secrets/github_deploy_key_factory")
        );
        let dm = find(&repos, "discordmod").expect("discordmod is registered");
        assert_eq!(dm.deploy_key, None);
        assert_eq!(
            dm.deploy_key_or(Path::new("/run/secrets/discordmod_deploy_key")),
            Path::new("/run/secrets/discordmod_deploy_key"),
            "entries without the field keep the daemon default"
        );
        // The gate: schedulability follows [settings].
        let settings = load_settings(&text);
        assert!(settings.self_modification);
        assert!(schedulable(&settings, cfg).is_ok());
        let closed = Settings {
            self_modification: false,
        };
        assert!(schedulable(&closed, cfg).is_err());
        assert!(schedulable(&closed, dm).is_ok());
        // Round-2 item 10: the PR pre-merge checklist is sourced from THIS
        // entry — required display names when pinned, local check commands
        // as the fallback — never a hardcoded list from another repo.
        assert_eq!(cfg.pr_checklist(), vec!["policy-recheck".to_string()]);
        let mut fallback = cfg.clone();
        fallback.required_checks.clear();
        assert_eq!(
            fallback.pr_checklist(),
            cfg.checks,
            "a repo pinning no required_checks lists the gates the daemon ran"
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
    fn missing_required_checks_or_reviewers_fails_parse() {
        // 8A §6: every repo must declare its CI gate and its reviewer set;
        // a registry that omits either is a hard startup failure, never a
        // silently empty list that would make every rollup trivially green.
        let no_checks = EXAMPLE.replace(
            "required_checks = [\n  \"floorplan matches the code (AGENT.MD §10)\",\n  \"PR details embed images (AGENT.MD §9)\",\n  \"fmt + clippy + test\",\n]\n",
            "",
        );
        assert_ne!(no_checks, EXAMPLE, "fixture replacement applied");
        let err = parse_registry(&no_checks).expect_err("missing required_checks must fail");
        assert!(err.to_string().contains("required_checks"), "{err}");
        let no_reviewers = EXAMPLE.replace("reviewers = [\"correctness\", \"security\"]\n", "");
        assert_ne!(no_reviewers, EXAMPLE, "fixture replacement applied");
        let err = parse_registry(&no_reviewers).expect_err("missing reviewers must fail");
        assert!(err.to_string().contains("reviewers"), "{err}");
    }

    #[test]
    fn ci_repro_may_be_omitted() {
        // Absence removes capability (CI-fix packet detail), not
        // enforcement: the field defaults to empty, the others do not.
        let text = EXAMPLE.replace(
            "ci_repro = [\n  { name = \"floorplan matches the code (AGENT.MD §10)\", command = \"python3 scripts/check_floorplan.py\" },\n]\n",
            "",
        );
        assert_ne!(text, EXAMPLE, "fixture replacement applied");
        let repos = parse_registry(&text).expect("omitted ci_repro parses");
        assert!(repos[0].ci_repro.is_empty());
    }

    #[test]
    fn m4_fields_must_be_carried_explicitly() {
        // registries/egress_allow/secrets have NO serde default: removing
        // any one is a hard parse failure, never a silently empty list
        // (the misspelled-key doctrine applied to whole fields — 11A §2).
        for key in ["registries", "egress_allow", "secrets"] {
            let needle = match key {
                "registries" => "registries = [\"crates.io\", \"static.crates.io\"]\n",
                "egress_allow" => "egress_allow = []\n",
                _ => "secrets = [\"DISCORD_BOT_TOKEN\", \"DISCORD_LOGIN_CLIENT_SECRET\", \"PROVIDER_OPENAI_API_KEY\", \"PROVIDER_LAYA_API_KEY\", \"PROVIDER_SUSHI_API_KEY\", \"ADMIN_SEED_TOKEN\"]\n",
            };
            let text = EXAMPLE.replace(needle, "");
            assert_ne!(text, EXAMPLE, "{key} fixture replacement applied");
            let err = parse_registry(&text).expect_err("missing field must fail");
            assert!(err.to_string().contains(key), "{key}: {err}");
        }
    }

    #[test]
    fn is_factory_defaults_absent_and_parses_explicit() {
        // Absence removes the marker, not enforcement (11A §2: the gate
        // still judges; the entry simply is not the factory).
        let repos = parse_registry(EXAMPLE).expect("registry parses");
        assert!(!repos[0].is_factory);
        let text = EXAMPLE.replace(
            "egress_allow = []\n",
            "egress_allow = []\nis_factory = true\n",
        );
        let repos = parse_registry(&text).expect("explicit is_factory parses");
        assert!(repos[0].is_factory);
    }

    #[test]
    fn missing_settings_table_means_gate_closed() {
        // No [settings] at all, and a malformed one, both read as
        // self_modification = false: absence is never permission (11A §2).
        assert!(!load_settings(EXAMPLE).self_modification);
        assert!(
            !load_settings("[settings]\nself_modification = \"yes\"\n").self_modification,
            "wrong type must read closed"
        );
        assert!(
            !load_settings("[settings]\nself_modifcation = true\n").self_modification,
            "typo'd gate key must read closed, not open"
        );
        assert!(
            !load_settings("this is not toml ][[[ ").self_modification,
            "unparseable text must read closed"
        );
        // And the explicit true is the only thing that opens it.
        assert!(load_settings("[settings]\nself_modification = true\n").self_modification);
    }

    #[test]
    fn schedulable_refuses_self_modification_while_flagged_off() {
        let closed = Settings {
            self_modification: false,
        };
        let open = Settings {
            self_modification: true,
        };
        let mut cfg = example();
        // Non-factory repos schedule regardless of the gate.
        assert_eq!(schedulable(&closed, &cfg), Ok(()));
        cfg.is_factory = true;
        // The factory entry with the gate down: refused, with the
        // operator-facing reason naming the gate and the repo.
        let err = schedulable(&closed, &cfg).expect_err("factory + closed gate refuses");
        assert!(err.starts_with("self-modification gate: "), "{err}");
        assert!(err.contains("discordmod"), "{err}");
        // The flag up, or the entry not the factory: allows.
        assert_eq!(schedulable(&open, &cfg), Ok(()));
        cfg.is_factory = false;
        assert_eq!(schedulable(&open, &cfg), Ok(()));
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
