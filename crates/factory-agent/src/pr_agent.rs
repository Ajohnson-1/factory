//! The PR-Agent advisory reviewer (M3 §10).
//!
//! One-shot container run of The-PR-Agent against an existing GitHub PR:
//! `review` publishes the PR-reviewer-guide comment, `improve` posts the
//! inline code suggestions. ADVISORY by policy: it never writes
//! `review_verdicts`/`findings`, and a failure is an advisory line, never a
//! state change (like token minting, 12A side-effect discipline).
//!
//! 11A deviation, documented in §10: PR-Agent takes its GitHub token and
//! model key only via environment variables (no file-mount option), so this
//! factory-owned container carries the token CONTENT in `env_assignments`
//! (`GITHUB__USER_TOKEN`). Agent launches keep the file-mount rule; M4
//! hardens. PR-Agent fetches the diff via the API and reads no repo file,
//! but the mandatory worktree bind is narrowed to the checkout under
//! review, read-only (M4-review finding 17, 11A §10): binding `/` exposed
//! the whole host namespace — /home, /etc, every credential file — to a
//! container carrying a user token; an escape there was unconfined.
//! `GithubOnly` maps to the
//! default bridge until the M4 firewall, which keeps the LAN LLM endpoint
//! reachable (§10).

use crate::RuntimeError;
use factory_exec::{
    DockerSandbox, EgressDest, EgressSource, ExecError, ExecResult, NetworkPolicy, TaskSpec,
};

/// Default image when `FACTORY_PR_AGENT_IMAGE` is unset. Digest-pinned
/// (2026-12-11 audit): a mutable `:latest` agent image that receives a
/// GitHub token by env must not be silently re-pointable upstream.
pub const DEFAULT_IMAGE: &str =
    "pragent/pr-agent@sha256:efc0620032694a336ab3d66720fed59507f5098c0a403244e200b1d976538007";

/// Launch knobs, all env-sourced (§10): the daemon enables the advisor with
/// `FACTORY_PR_AGENT=true` and points it at the local OpenAI-completions
/// endpoint; the model id arrives bare and gains the `openai/` provider
/// prefix here, so `CONFIG__MODEL` is exactly one prefixed id either way.
/// The model key is a knob too: `FACTORY_LLM_API_KEY` rides `OPENAI__KEY`
/// (the local omlx server rejects keyless calls); unset keeps the legacy
/// `"none"` placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrAgentCfg {
    pub image: String,
    pub model: String,
    pub api_base: String,
    pub api_key: String,
}

impl PrAgentCfg {
    /// Off unless `FACTORY_PR_AGENT=true`; on, a missing LLM knob is a hard
    /// `Launch` error (half-wired advisor = silent no-op, worse than loud).
    pub fn from_env() -> Result<Option<PrAgentCfg>, RuntimeError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Pure knob resolution over a getter (tests pass closures: no process
    /// env mutation, parallel-safe).
    fn from_lookup(
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<PrAgentCfg>, RuntimeError> {
        let on = get("FACTORY_PR_AGENT").is_some_and(|v| v.trim() == "true");
        if !on {
            return Ok(None);
        }
        let knob = |name: &str| -> Result<String, RuntimeError> {
            get(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    RuntimeError::Launch(format!("pr-agent enabled but {name} is unset"))
                })
        };
        let api_base = knob("FACTORY_LLM_API_BASE")?;
        let model = knob("FACTORY_LLM_MODEL")?;
        // Provider prefix exactly once: a bare id gains `openai/`, an
        // already-prefixed id passes through.
        let model = if model.contains('/') {
            model
        } else {
            format!("openai/{model}")
        };
        // The local omlx server rejects keyless calls (401) on every route:
        // the key is an optional knob — unset (or blank) keeps the legacy
        // keyless shape ("none"), which only auth-ignoring servers accept.
        let api_key = get("FACTORY_LLM_API_KEY")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "none".to_string());
        let image = get("FACTORY_PR_AGENT_IMAGE")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_IMAGE.to_string());
        Ok(Some(PrAgentCfg {
            image,
            model,
            api_base,
            api_key,
        }))
    }
}

/// Single-quote for the `sh -c` script body.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The §10-pinned inner script: review then improve, URL shell-quoted.
fn pr_agent_script(pr_url: &str) -> String {
    let url = shell_quote(pr_url);
    format!("pr-agent --pr_url {url} review && pr-agent --pr_url {url} improve")
}

/// `host[:port]` from an OpenAI-completions base URL (11A §2): the egress
/// firewall speaks bare host literals, so the scheme and everything from
/// the first path segment down are stripped — `http://192.168.0.126:8088/v1`
/// declares exactly `192.168.0.126:8088`. An empty result (bare scheme,
/// path-only knob) stays empty on purpose: it fails `spec_violations`'s
/// destination-shape gate at launch, loud not silent.
fn llm_host_port(api_base: &str) -> String {
    let rest = match api_base.find("://") {
        Some(i) => &api_base[i + 3..],
        None => api_base,
    };
    rest.split('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Pure spec assembly (mirrors `build_spec`: the allowlist is exactly the
/// assignment names, because landed `spec_violations` gates every
/// assignment against it — §10's "`&[]` equivalent" predates that gate).
/// `run_id` doubles as the container name (§10); `task_id` is recovered
/// from the `factory-task<id>-…` convention like `build_spec` does.
/// TaskSpec carries no sandbox timeout field (verified), so
/// `runner_timeout_secs` is baked into the command as `timeout <secs> sh -c
/// <script>` — `omp_argv` does the same with `--max-time`, the container is
/// the session boundary here.
pub fn pr_agent_spec(
    cfg: &PrAgentCfg,
    github_token: &str,
    pr_url: &str,
    runner_timeout_secs: u64,
    run_id: &str,
    checkout: &std::path::Path,
) -> TaskSpec {
    let env_assignments = vec![
        // Token CONTENT in env, never in argv (documented 11A deviation).
        ("GITHUB__USER_TOKEN".to_string(), github_token.to_string()),
        ("OPENAI__KEY".to_string(), cfg.api_key.clone()),
        ("OPENAI__API_BASE".to_string(), cfg.api_base.clone()),
        ("CONFIG__MODEL".to_string(), cfg.model.clone()),
        (
            "CONFIG__CUSTOM_MODEL_MAX_TOKENS".to_string(),
            "250000".to_string(),
        ),
        ("CONFIG__FALLBACK_MODELS".to_string(), "[]".to_string()),
        ("CONFIG__AI_TIMEOUT".to_string(), "300".to_string()),
        (
            "CONFIG__PUBLISH_OUTPUT_PROGRESS".to_string(),
            "false".to_string(),
        ),
    ];
    let env_allowlist = env_assignments.iter().map(|(k, _)| k.clone()).collect();
    TaskSpec {
        task_id: crate::task_id_from_container_name(run_id),
        runner_image: cfg.image.clone(),
        // Narrowed bind (finding 17): the checkout under review, mounted
        // ro at /work — PR-Agent reads no file from it (the diff comes via
        // the API), but the bind is mandatory and `/` was over-broad.
        worktree: checkout.to_path_buf(),
        network: NetworkPolicy::GithubOnly,
        env_allowlist,
        mounts: vec![],
        cache_volumes: vec![],
        container_name: run_id.to_string(),
        worktree_readonly: true,
        command: vec![
            "sh".to_string(),
            "-c".to_string(),
            format!(
                "timeout {runner_timeout_secs} sh -c {}",
                shell_quote(&pr_agent_script(pr_url))
            ),
        ],
        env_assignments,
        // The one identity carrying the token as env (11A deviation §10):
        // PR-Agent's documented interface is env variables, so the token
        // CONTENT rides `GITHUB__USER_TOKEN` here — preserved unchanged,
        // M4 hardening of agent launches (11A §5) does not touch it.
        allow_credential_env: true,
        // The advisor's only non-baseline destination is the runtime model
        // endpoint (11A §2: daemon-config, never agent-chosen); GitHub API
        // reach is `BASELINE_EGRESS`. It authenticates through the env
        // deviation above; no file mount exists any more (11A §5).
        egress: vec![EgressDest {
            destination: llm_host_port(&cfg.api_base),
            source: EgressSource::RuntimeLlm,
        }],
    }
}

/// Last non-empty lines of a finished run, stderr first, for error triage
/// (same tail-quote voice as `parse_run_output`).
fn failure_tail(exec: &ExecResult) -> String {
    let lines: Vec<&str> = exec
        .stderr
        .lines()
        .chain(exec.stdout.lines())
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(8)
        .collect();
    if lines.is_empty() {
        return "<no output>".to_string();
    }
    lines.into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// One-shot advisory review of an existing PR: `review` + `improve`.
/// Synchronous (hidden-in-TaskSpec pattern: the caller runs it in its own
/// thread). Returns the captured stdout+stderr (same `capture_stdio` path
/// `build_spec` runs use); a non-zero container exit is
/// `Launch(summary tail)` — advisory: the caller logs and moves on, never
/// an AgentRunFailed event or state change (§10).
pub fn run_pr_agent_review(
    cfg: &PrAgentCfg,
    github_token: &str,
    pr_url: &str,
    runner_timeout_secs: u64,
    run_id: &str,
    checkout: &std::path::Path,
) -> Result<String, RuntimeError> {
    let spec = pr_agent_spec(
        cfg,
        github_token,
        pr_url,
        runner_timeout_secs,
        run_id,
        checkout,
    );
    let exec = DockerSandbox::run(&spec, None).map_err(|e| match e {
        ExecError::SpecViolations(v) => RuntimeError::Launch(format!("launch rejected: {v:?}")),
        ExecError::Docker(d) => RuntimeError::Launch(d),
    })?;
    if exec.exit_code != 0 {
        return Err(RuntimeError::Launch(format!(
            "pr-agent exit {}: {}",
            exec.exit_code,
            failure_tail(&exec)
        )));
    }
    Ok(format!("{}\n{}", exec.stdout, exec.stderr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    fn cfg() -> PrAgentCfg {
        PrAgentCfg {
            image: DEFAULT_IMAGE.to_string(),
            model: "openai/Sushi".to_string(),
            api_base: "http://192.168.0.126:8088/v1".to_string(),
            api_key: "none".to_string(),
        }
    }

    #[test]
    fn from_lookup_off_is_none() {
        assert_eq!(
            PrAgentCfg::from_lookup(env(&[])).unwrap(),
            None,
            "unset knob = off"
        );
        assert_eq!(
            PrAgentCfg::from_lookup(env(&[
                ("FACTORY_PR_AGENT", "false"),
                ("FACTORY_LLM_MODEL", "x")
            ]))
            .unwrap(),
            None,
            "off ignores the rest of the env"
        );
    }

    #[test]
    fn from_lookup_on_requires_knobs() {
        let missing_base = PrAgentCfg::from_lookup(env(&[
            ("FACTORY_PR_AGENT", "true"),
            ("FACTORY_LLM_MODEL", "Sushi"),
        ]));
        assert!(
            matches!(missing_base, Err(RuntimeError::Launch(m)) if m.contains("FACTORY_LLM_API_BASE"))
        );
        let missing_model = PrAgentCfg::from_lookup(env(&[
            ("FACTORY_PR_AGENT", "true"),
            ("FACTORY_LLM_API_BASE", "http://h/v1"),
        ]));
        assert!(
            matches!(missing_model, Err(RuntimeError::Launch(m)) if m.contains("FACTORY_LLM_MODEL"))
        );
        let empty_base = PrAgentCfg::from_lookup(env(&[
            ("FACTORY_PR_AGENT", "true"),
            ("FACTORY_LLM_API_BASE", "  "),
            ("FACTORY_LLM_MODEL", "Sushi"),
        ]));
        assert!(
            matches!(empty_base, Err(RuntimeError::Launch(_))),
            "blank = missing"
        );
    }

    #[test]
    fn from_lookup_full_env_prefixes_bare_model_once() {
        let c = PrAgentCfg::from_lookup(env(&[
            ("FACTORY_PR_AGENT", "true"),
            ("FACTORY_LLM_API_BASE", "http://192.168.0.126:8088/v1"),
            ("FACTORY_LLM_MODEL", "Qwen4-35B-A3B-8bit"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(c.api_base, "http://192.168.0.126:8088/v1");
        assert_eq!(c.model, "openai/Qwen4-35B-A3B-8bit");
        assert_eq!(c.image, DEFAULT_IMAGE);
        let prefixed = PrAgentCfg::from_lookup(env(&[
            ("FACTORY_PR_AGENT", "true"),
            ("FACTORY_LLM_API_BASE", "http://h/v1"),
            ("FACTORY_LLM_MODEL", "openai/Sushi"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(prefixed.model, "openai/Sushi", "prefix added exactly once");
        let custom = PrAgentCfg::from_lookup(env(&[
            ("FACTORY_PR_AGENT", "true"),
            ("FACTORY_LLM_API_BASE", "http://h/v1"),
            ("FACTORY_LLM_MODEL", "Sushi"),
            ("FACTORY_PR_AGENT_IMAGE", "registry.local/pragent:pinned"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(custom.image, "registry.local/pragent:pinned");
    }

    #[test]
    fn from_lookup_key_knob_rides_openai_key() {
        let c = PrAgentCfg::from_lookup(env(&[
            ("FACTORY_PR_AGENT", "true"),
            ("FACTORY_LLM_API_BASE", "http://h/v1"),
            ("FACTORY_LLM_MODEL", "m"),
            ("FACTORY_LLM_API_KEY", "sk-live"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(c.api_key, "sk-live");
        let spec = pr_agent_spec(
            &c,
            "tok",
            "https://github.com/o/r/pull/1",
            60,
            "factory-task1-pragent-abc",
            std::path::Path::new("/w"),
        );
        assert_eq!(
            spec.env_assignments[1],
            ("OPENAI__KEY".to_string(), "sk-live".to_string()),
            "the key rides OPENAI__KEY, never argv"
        );
        // Unset (or blank) keeps the legacy keyless shape: PR-Agent's
        // documented "none" placeholder, which auth-ignoring servers accept.
        let d = PrAgentCfg::from_lookup(env(&[
            ("FACTORY_PR_AGENT", "true"),
            ("FACTORY_LLM_API_BASE", "http://h/v1"),
            ("FACTORY_LLM_MODEL", "m"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(d.api_key, "none");
    }

    #[test]
    fn spec_shape_token_in_env_never_in_argv() {
        let spec = pr_agent_spec(
            &cfg(),
            "ghp_secretcontents",
            "https://github.com/o/r/pull/16",
            900,
            "factory-task7-pragent-abc1234",
            std::path::Path::new("/host/checkout"),
        );
        assert_eq!(spec.task_id, 7);
        assert_eq!(spec.runner_image, DEFAULT_IMAGE);
        assert_eq!(
            spec.worktree,
            PathBuf::from("/host/checkout"),
            "narrowed bind: the checkout under review, not the host root (finding 17)"
        );
        assert!(spec.worktree_readonly);
        assert!(spec.mounts.is_empty() && spec.cache_volumes.is_empty());
        assert_eq!(spec.network, NetworkPolicy::GithubOnly);
        assert_eq!(spec.container_name, "factory-task7-pragent-abc1234");
        // §10 env recipe, exactly and in order.
        let names: Vec<&str> = spec
            .env_assignments
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "GITHUB__USER_TOKEN",
                "OPENAI__KEY",
                "OPENAI__API_BASE",
                "CONFIG__MODEL",
                "CONFIG__CUSTOM_MODEL_MAX_TOKENS",
                "CONFIG__FALLBACK_MODELS",
                "CONFIG__AI_TIMEOUT",
                "CONFIG__PUBLISH_OUTPUT_PROGRESS",
            ]
        );
        assert_eq!(spec.env_assignments[0].1, "ghp_secretcontents");
        assert_eq!(spec.env_assignments[1].1, "none");
        assert_eq!(spec.env_assignments[3].1, "openai/Sushi");
        assert_eq!(spec.env_assignments[4].1, "250000");
        assert_eq!(
            spec.env_allowlist,
            names.iter().map(|n| n.to_string()).collect::<Vec<_>>()
        );
        // Command: sh -c, timeout-baked, §10 script inside, token absent.
        assert_eq!(spec.command[0], "sh");
        assert_eq!(spec.command[1], "-c");
        let body = &spec.command[2];
        assert!(body.starts_with("timeout 900 sh -c 'pr-agent --pr_url '"));
        assert!(
            body.contains(
                r"review && pr-agent --pr_url '\''https://github.com/o/r/pull/16'\'' improve"
            ),
            "outer shell_quote escapes the inner URL quotes: {body}"
        );
        let argv = spec.command.join(" ");
        assert!(!argv.contains("ghp_secretcontents"), "token never in argv");
        // M4 egress tags (11A §2): exactly the runtime model endpoint,
        // host[:port] spelled from the api_base knob; no token bind —
        // this identity keeps the env deviation, not the file mount.
        assert_eq!(
            spec.egress,
            vec![EgressDest {
                destination: "192.168.0.126:8088".to_string(),
                source: EgressSource::RuntimeLlm,
            }]
        );
    }

    #[test]
    fn llm_host_port_strips_scheme_and_path() {
        assert_eq!(
            llm_host_port("http://192.168.0.126:8088/v1"),
            "192.168.0.126:8088"
        );
        assert_eq!(
            llm_host_port("https://llm.example.com/v1/"),
            "llm.example.com"
        );
        assert_eq!(llm_host_port("http://localhost:8080"), "localhost:8080");
        assert_eq!(llm_host_port("192.168.0.126:8088"), "192.168.0.126:8088");
        // Malformed knobs stay loud failures downstream (destination-shape
        // gate), never silently become an empty host literal.
        assert_eq!(llm_host_port("http://"), "");
        assert_eq!(llm_host_port("http:///v1"), "");
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }
}
