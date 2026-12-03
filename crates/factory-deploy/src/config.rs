//! Deploy-target config (port of scripts/lib/deploy-config.js at 4c75b7bc:).
//!
//! Every key has a hard-coded default EXCEPT `DEPLOY_HOST` for the
//! docker-ssh driver — the VM address is unknown at merge time, so an
//! empty/missing value lands in [`ConfigError`] and the CLI exits 2 (loud,
//! ZERO remote calls) instead of guessing. The `self` driver runs in place:
//! `host` stays `None` and commands execute locally through the caller's
//! [`crate::ssh::Runner`].
//!
//! Registry-fed fields (`repo_url`, `image_repo`, `base_branch`, `dir`, …)
//! come from config/repos.toml in the wiring layer; the env vars below are
//! the laptop/daemon-side overrides the old Node CLIs honored.

use std::fmt;

use serde::Deserialize;

/// Which deploy driver fills this spec (config/repos.toml `deploy.driver`).
/// The wire vocabulary is exactly `"docker-ssh" | "self"` — the spelling
/// every producer uses (repos.toml, `DEPLOY_DRIVER`, the CLI stage name,
/// [`DeploySpec::from_env_and_defaults`]'s hand parse). Spelled explicitly,
/// not `rename_all = "kebab-case"`: the kebab-case form of `SelfDriver` is
/// "self-driver", which nothing in the system writes, and the serde derive
/// would reject the real "self" spelling at the CLI registry seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Driver {
    /// Build + docker-compose on a remote host over ssh.
    #[serde(rename = "docker-ssh")]
    DockerSsh,
    /// Fast-forward the factory runtime clone + arm the daemon restart.
    #[serde(rename = "self")]
    SelfDriver,
}

/// Hard-coded defaults from the old scripts/lib/deploy-config.js
/// DEPLOY_DEFAULTS (host has none, on purpose).
pub const DEFAULT_USER: &str = "factory";
pub const DEFAULT_KEY_PATH: &str = "~/.ssh/factory_deploy_ed25519";
pub const DEFAULT_DIR: &str = "/opt/discord-bot";
pub const DEFAULT_REPO_URL: &str = "git@github.com:Ajohnson-1/discord-bot.git";
pub const DEFAULT_IMAGE_REPO: &str = "ghcr.io/ajohnson-1/discord-bot";
pub const DEFAULT_BASE_BRANCH: &str = "master";

/// The deploy-target configuration shared by both drivers. Field order and
/// types are the fixed inter-agent contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploySpec {
    /// Which driver runs (docker-ssh | self).
    pub driver: Driver,
    /// Target host; `None` = run in place (self driver). Required by the
    /// docker-ssh driver — unset lands in [`ConfigError`] (exit 2).
    pub host: Option<String>,
    /// SSH user on the target host.
    pub user: String,
    /// Laptop/daemon-side identity file, tilde-expanded at load.
    pub key_path: String,
    /// Target directory (docker-ssh: compose dir; self: runtime clone).
    pub dir: String,
    /// Upstream git remote (scp-style or URL).
    pub repo_url: String,
    /// Image repository the tag is built under (`<image_repo>:sha-<short7>`).
    pub image_repo: String,
    /// Default build/deploy ref.
    pub base_branch: String,
    /// Actor recorded in the append-only history entries; `None` falls back
    /// through [`resolve_actor`].
    pub deploy_actor: Option<String>,
}

/// Config/preflight failure — the exit-2 path (never a remote call).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub Vec<String>);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "deploy config error: {}", self.0.join("; "))
    }
}

impl std::error::Error for ConfigError {}

impl ConfigError {
    /// CLI exit code for a config failure (mirrors the old deploy.js: 2).
    pub fn exit_code(&self) -> i32 {
        2
    }
}

fn pick_opt(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) => {
            let v = v.trim().to_string();
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        }
        Err(_) => None,
    }
}

/// Deploy history actor for a spec: explicit `deploy_actor` → `USER` →
/// `"unknown"` (laptop-side resolution; the target machine has no identity
/// of its own, so the actor rides inside the history JSON).
pub fn resolve_actor(spec: &DeploySpec) -> String {
    if let Some(a) = &spec.deploy_actor {
        if !a.trim().is_empty() {
            return a.trim().to_string();
        }
    }
    std::env::var("USER")
        .ok()
        .filter(|u| !u.trim().is_empty())
        .map(|u| u.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

impl DeploySpec {
    /// Defaults + env overrides (DEPLOY_HOST / DEPLOY_ACTOR plus the old
    /// deploy-config.js keys). An explicit empty `DEPLOY_HOST=` counts as
    /// unset. Every docker-ssh driver invocation must load through here or
    /// prove `host` set some other way.
    pub fn from_env_and_defaults() -> Result<DeploySpec, ConfigError> {
        let driver = match pick_opt("DEPLOY_DRIVER").as_deref() {
            None | Some("docker-ssh") => Driver::DockerSsh,
            Some("self") => Driver::SelfDriver,
            Some(other) => {
                return Err(ConfigError(vec![format!(
                    "DEPLOY_DRIVER={other} — expected docker-ssh or self"
                )]))
            }
        };
        let host = pick_opt("DEPLOY_HOST");
        let spec = DeploySpec {
            driver,
            host,
            user: pick_opt("DEPLOY_USER").unwrap_or_else(|| DEFAULT_USER.to_string()),
            key_path: expand_tilde(
                pick_opt("DEPLOY_KEY")
                    .as_deref()
                    .unwrap_or(DEFAULT_KEY_PATH),
            ),
            dir: pick_opt("DEPLOY_DIR").unwrap_or_else(|| DEFAULT_DIR.to_string()),
            repo_url: pick_opt("DEPLOY_REPO").unwrap_or_else(|| DEFAULT_REPO_URL.to_string()),
            image_repo: pick_opt("DEPLOY_IMAGE_REPO")
                .unwrap_or_else(|| DEFAULT_IMAGE_REPO.to_string()),
            base_branch: pick_opt("DEPLOY_BASE_BRANCH")
                .unwrap_or_else(|| DEFAULT_BASE_BRANCH.to_string()),
            deploy_actor: pick_opt("DEPLOY_ACTOR"),
        };
        spec.validate()?;
        Ok(spec)
    }

    /// Fail-closed host guard for the docker-ssh driver (exit 2, zero remote
    /// calls). The `self` driver legitimately runs with `host: None`.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.driver == Driver::DockerSsh && self.host.as_deref().unwrap_or("").trim().is_empty()
        {
            return Err(ConfigError(vec![
                "DEPLOY_HOST unset — set the deploy host address in .env or the environment (no default; docs/deploy-host.md)"
                    .to_string(),
            ]));
        }
        Ok(())
    }
}

/// Expand a leading `~`/`~/` against `$HOME` (laptop-side identity file for
/// `ssh -i`; remote-side `~/.ssh/...` paths stay literal in the commands).
pub fn expand_tilde(p: &str) -> String {
    if p == "~" {
        return home_dir().unwrap_or_else(|| p.to_string());
    }
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return format!("{home}/{rest}");
        }
    }
    p.to_string()
}

fn home_dir() -> Option<String> {
    std::env::var("HOME").ok().filter(|h| !h.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialize env-mutating tests (process env is shared across threads).
    fn lock() -> std::sync::MutexGuard<'static, ()> {
        crate::ssh::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn expand_tilde_rewrites_home_paths_only() {
        let _g = lock();
        std::env::set_var("HOME", "/home/testhome");
        assert_eq!(
            expand_tilde("~/.ssh/factory_deploy_ed25519"),
            "/home/testhome/.ssh/factory_deploy_ed25519"
        );
        assert_eq!(expand_tilde("~"), "/home/testhome");
        assert_eq!(expand_tilde("/run/secrets/key"), "/run/secrets/key");
        assert_eq!(expand_tilde("~other/x"), "~other/x");
    }

    #[test]
    fn unset_deploy_host_is_the_config_error_path() {
        let _g = lock();
        for k in ["DEPLOY_HOST", "DEPLOY_ACTOR", "DEPLOY_DRIVER"] {
            std::env::remove_var(k);
        }
        // docker-ssh + no host ⇒ exit 2 config error, loud and early.
        let e = DeploySpec::from_env_and_defaults()
            .expect_err("DEPLOY_HOST was removed ⇒ must be the config-error path");
        assert_eq!(e.exit_code(), 2);
        assert!(e.0[0].contains("DEPLOY_HOST unset"));
        // every other key has a hard default
        let spec = DeploySpec {
            driver: Driver::DockerSsh,
            host: Some("deploy.example".into()),
            user: DEFAULT_USER.into(),
            key_path: DEFAULT_KEY_PATH.into(),
            dir: DEFAULT_DIR.into(),
            repo_url: DEFAULT_REPO_URL.into(),
            image_repo: DEFAULT_IMAGE_REPO.into(),
            base_branch: DEFAULT_BASE_BRANCH.into(),
            deploy_actor: None,
        };
        spec.validate().expect("host set ⇒ no error");
        assert_eq!(spec.user, "factory");
        assert_eq!(spec.base_branch, "master");
    }

    #[test]
    fn empty_or_blank_env_values_count_as_unset() {
        let _g = lock();
        std::env::set_var("DEPLOY_HOST", "");
        std::env::set_var("DEPLOY_ACTOR", "   ");
        let spec = DeploySpec::from_env_and_defaults();
        assert!(
            spec.is_err(),
            "empty DEPLOY_HOST must be the config-error path"
        );
        let err = spec.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("DEPLOY_HOST unset"));
        std::env::remove_var("DEPLOY_HOST");
        std::env::remove_var("DEPLOY_ACTOR");
    }

    #[test]
    fn unknown_deploy_driver_value_is_rejected() {
        let _g = lock();
        std::env::set_var("DEPLOY_DRIVER", "kubernetes");
        let e = DeploySpec::from_env_and_defaults().unwrap_err();
        assert!(e.to_string().contains("DEPLOY_DRIVER=kubernetes"));
        std::env::remove_var("DEPLOY_DRIVER");
    }

    #[test]
    fn driver_serde_spells_the_registry_and_env_vocabulary() {
        // The CLI seam parses the registry's `deploy.driver` string through
        // `serde_json::from_value::<Driver>`; every producer in the system
        // spells the drivers "docker-ssh" | "self" (repos.toml,
        // DEPLOY_DRIVER, the CLI stage name). The kebab-case rename of
        // `SelfDriver` ("self-driver") matched nothing and rejected the
        // real spelling; anything else stays a config-failure typo.
        for (text, want) in [
            ("docker-ssh", Driver::DockerSsh),
            ("self", Driver::SelfDriver),
        ] {
            let got: Driver = serde_json::from_value(serde_json::Value::String(text.to_string()))
                .unwrap_or_else(|e| panic!("{text:?} must deserialize: {e}"));
            assert_eq!(got, want);
        }
        for text in ["self-driver", "SelfDriver", "kubernetes", ""] {
            assert!(
                serde_json::from_value::<Driver>(serde_json::Value::String(text.to_string()))
                    .is_err(),
                "{text:?} is a typo, not a driver"
            );
        }
    }

    #[test]
    fn self_driver_allows_host_none() {
        let spec = DeploySpec {
            driver: Driver::SelfDriver,
            host: None,
            user: "factory".into(),
            key_path: "/k".into(),
            dir: "/home/factory/factory".into(),
            repo_url: "git@github.com:Ajohnson-1/factory.git".into(),
            image_repo: "unused".into(),
            base_branch: "master".into(),
            deploy_actor: Some(" tester ".into()),
        };
        spec.validate().expect("self driver needs no host");
        assert_eq!(resolve_actor(&spec), "tester"); // trimmed
    }
}
