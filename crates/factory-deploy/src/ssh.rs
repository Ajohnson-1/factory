//! The ssh seam (port of scripts/lib/deploy-ssh.js at 4c75b7bc:).
//!
//! Dependency-injected runner: unit tests fake it in-process; the real
//! [`SshRunner`] spawns `ssh` with a structured argv. ssh receives a
//! structured argv array (no local shell interpolation) and the remote
//! command is ONE string argument — quoting inside uses single-quoted
//! literals only ([`quote`]).

use std::io::Write;
use std::process::{Command, Stdio};

use crate::config::{ConfigError, DeploySpec};

/// Result of one remote command. `code == None` means the process was
/// killed / timed out / failed to spawn — callers treat it as an error
/// (the old Node seam's `code: null`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// Exit code; `None` on timeout/kill/spawn failure.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Injectable command seam. `cmd` is a complete shell command line (for
/// ssh drivers: the single remote argv element); `stdin` is an optional
/// payload; `timeout_ms` bounds the process.
pub trait Runner {
    fn run(&self, cmd: &str, stdin: Option<&str>, timeout_ms: u64) -> Run;
}

/// Default per-command ssh timeout (old deploy-ssh.js 30 000 ms).
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// `git fetch` timeout (old deploy.js: 120 000 ms).
pub const FETCH_TIMEOUT_MS: u64 = 120_000;
/// `docker compose up` timeout (old deploy.js: 120 000 ms).
pub const COMPOSE_TIMEOUT_MS: u64 = 120_000;
/// `docker build` timeout (old deploy.js: 30 min).
pub const BUILD_TIMEOUT_MS: u64 = 1_800_000;
/// `systemd-run` arm timeout (old deploy-factory.js: 15 s).
pub const ARM_TIMEOUT_MS: u64 = 15_000;
/// Local self-driver git timeout (old defaultGitRunner: 120 s).
pub const SELF_GIT_TIMEOUT_MS: u64 = 120_000;
/// Hard cap on a captured stdout tail (old deploy.js sliced errors to 400).
pub const DETAIL_LIMIT: usize = 400;

/// Single-quote a string for the REMOTE shell (the whole remote command is
/// already one argv element; the remote sh parses it). `'x'` → `''\''x'\'''`.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Trim + truncate a failure detail to [`DETAIL_LIMIT`] chars, stderr first
/// (old deploy.js `(r.stderr || r.stdout || '').trim().slice(0, 400)`).
pub fn detail(r: &Run) -> String {
    let d = if !r.stderr.trim().is_empty() {
        r.stderr.trim()
    } else {
        r.stdout.trim()
    };
    d.chars().take(DETAIL_LIMIT).collect()
}

/// Exact ssh argv for one remote command: the program name, the pinned
/// hardening options, `user@host`, and the command as ONE trailing string.
/// With `host: None` the target degrades to `user@` (callers must guard
/// host presence before dispatch — see [`DeploySpec::validate`]).
pub fn ssh_argv(spec: &DeploySpec, cmd: &str) -> Vec<String> {
    let target = format!("{}@{}", spec.user, spec.host.as_deref().unwrap_or(""));
    vec![
        "ssh".into(),
        "-i".into(),
        spec.key_path.clone(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
        target,
        cmd.into(),
    ]
}

/// Real [`Runner`]: spawns `timeout -k 5 <secs> ssh …` so a hung remote
/// command cannot outlive its slot; a timeout is reported as `code: None`.
/// stdout/stderr land in per-call temp files (a fill-buffer pipe deadlock
/// would hang the kill timer) and are removed afterwards.
#[derive(Debug)]
pub struct SshRunner {
    spec: DeploySpec,
}

impl SshRunner {
    /// Build from a spec; errors on the docker-ssh + no-host config path
    /// (exit 2 semantics, zero remote calls).
    pub fn new(spec: &DeploySpec) -> Result<SshRunner, ConfigError> {
        spec.validate()?;
        Ok(SshRunner { spec: spec.clone() })
    }

    /// A driver-neutral runner over the same spec (self driver pointed at a
    /// host over ssh, when the wiring supplies one).
    pub fn over(spec: &DeploySpec) -> SshRunner {
        SshRunner { spec: spec.clone() }
    }
}

impl Runner for SshRunner {
    fn run(&self, cmd: &str, stdin: Option<&str>, timeout_ms: u64) -> Run {
        let (program, args) = ssh_spawn_argv(&self.spec, cmd, timeout_ms);
        spawn_captured(&program, &args, stdin, timeout_ms, "ssh")
    }
}

/// The exact (program, args) an ssh spawn takes: coreutils
/// `timeout -k 5 <secs> ssh <hardening…> user@host <cmd>` — the WRAPPER is
/// the program and `ssh` is the first wrapped arg. Prepending the timeout
/// flags to ssh's own argv instead (spawning `ssh -k 5 30 …`) made ssh parse
/// `-k` as agent-forward-confirm and take `5` as the HOSTNAME — the first
/// live docker-ssh round-trip (2026-12-03) failed with
/// `ssh: connect to host 0.0.0.5 port 22` before any remote call landed.
fn ssh_spawn_argv(spec: &DeploySpec, cmd: &str, timeout_ms: u64) -> (String, Vec<String>) {
    timeout_wrap(&ssh_argv(spec, cmd), timeout_ms)
}

/// In-place command runner for the `self` driver (and local smoke wiring):
/// `sh -c <cmd>` under the same timeout/temp-file discipline as
/// [`SshRunner`]. Kept out of the lib.rs re-export list (fixed contract);
/// reachable as `factory_deploy::ssh::LocalRunner`.
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalRunner;

impl LocalRunner {
    pub fn new() -> LocalRunner {
        LocalRunner
    }
}

impl Runner for LocalRunner {
    fn run(&self, cmd: &str, stdin: Option<&str>, timeout_ms: u64) -> Run {
        let (program, args) = timeout_wrap(&["sh".into(), "-c".into(), cmd.into()], timeout_ms);
        spawn_captured(&program, &args, stdin, timeout_ms, "sh")
    }
}

/// `timeout -k 5 <secs>` wrapped around every real spawn.
fn timeout_prefix(timeout_ms: u64) -> Vec<String> {
    let secs = timeout_ms.div_ceil(1000).max(1).to_string();
    vec!["-k".into(), "5".into(), secs]
}

/// Wrap a full `<program> <args…>` argv in coreutils `timeout`: returns the
/// spawn pair `(program, args)` where program is `timeout` and args is the
/// timeout flags followed by the WHOLE wrapped argv, wrapper-program-first.
fn timeout_wrap(argv: &[String], timeout_ms: u64) -> (String, Vec<String>) {
    let mut args = timeout_prefix(timeout_ms);
    args.extend(argv.iter().cloned());
    ("timeout".into(), args)
}

/// Spawn `program args…` with stdin payload, capturing stdout/stderr into
/// per-call temp files (fill-buffer pipe deadlock would hang the kill
/// timer); files removed afterwards.
fn spawn_captured(
    program: &str,
    args: &[String],
    stdin: Option<&str>,
    timeout_ms: u64,
    what: &str,
) -> Run {
    let out_path = temp_path("out");
    let err_path = temp_path("err");
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::piped());
    let out_file = match std::fs::File::create(&out_path) {
        Ok(f) => f,
        Err(e) => {
            return Run {
                code: None,
                stdout: String::new(),
                stderr: format!("temp file {out_path:?}: {e}"),
            }
        }
    };
    let err_file = match std::fs::File::create(&err_path) {
        Ok(f) => f,
        Err(e) => {
            let _ = std::fs::remove_file(&out_path);
            return Run {
                code: None,
                stdout: String::new(),
                stderr: format!("temp file {err_path:?}: {e}"),
            };
        }
    };
    command
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&out_path);
            let _ = std::fs::remove_file(&err_path);
            return Run {
                code: None,
                stdout: String::new(),
                stderr: format!("{what} spawn failed: {e}"),
            };
        }
    };
    {
        let mut pipe = child.stdin.take();
        if let Some(payload) = stdin {
            if let Some(p) = pipe.as_mut() {
                let _ = p.write_all(payload.as_bytes());
            }
        }
        // pipe dropped (Some) or closed (None) here
    }
    let status = match child.wait() {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_file(&out_path);
            let _ = std::fs::remove_file(&err_path);
            return Run {
                code: None,
                stdout: String::new(),
                stderr: format!("{what} wait failed: {e}"),
            };
        }
    };
    let stdout = std::fs::read_to_string(&out_path).unwrap_or_default();
    let stderr_file = std::fs::read_to_string(&err_path).unwrap_or_default();
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);
    let code = status.code();
    // timeout -k: exit 124 (TERM) / 137 (KILL) ⇒ reported as None
    let code = if matches!(code, Some(124) | Some(137)) {
        None
    } else {
        code
    };
    let stderr = if code.is_none() && stderr_file.trim().is_empty() {
        format!("{what} command timed out after {timeout_ms} ms")
    } else {
        stderr_file
    };
    Run {
        code,
        stdout,
        stderr,
    }
}

fn temp_path(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = crate::selfdrv::thread_seq();
    std::env::temp_dir().join(format!("factory-deploy-{pid}-{nanos}-{tag}-{seq}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Driver, DEFAULT_USER};

    fn spec() -> DeploySpec {
        DeploySpec {
            driver: Driver::DockerSsh,
            host: Some("10.0.0.9".into()),
            user: DEFAULT_USER.into(),
            key_path: "/home/me/.ssh/factory_deploy_ed25519".into(),
            dir: "/opt/discord-bot".into(),
            repo_url: "git@github.com:Ajohnson-1/discord-bot.git".into(),
            image_repo: "ghcr.io/ajohnson-1/discord-bot".into(),
            base_branch: "master".into(),
            deploy_actor: Some(" tester ".into()),
        }
    }

    #[test]
    fn ssh_argv_is_exact_and_command_is_one_string() {
        let cmd = "printf '%s\\n' 'it'\\''s quoted | x' >> /opt/discord-bot/.deploy-history";
        let argv = ssh_argv(&spec(), cmd);
        let want: Vec<String> = [
            "ssh",
            "-i",
            "/home/me/.ssh/factory_deploy_ed25519",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=accept-new",
            "factory@10.0.0.9",
            cmd,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(argv, want);
        // one-string rule: the command survives as exactly ONE argv element
        assert_eq!(argv.len(), 9);
        assert_eq!(argv.last().unwrap(), cmd);
        assert_eq!(
            argv.iter()
                .filter(|a| a.contains(".deploy-history"))
                .count(),
            1
        );
    }

    #[test]
    fn quote_escapes_single_quotes() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("it's"), r#"'it'\''s'"#);
        assert_eq!(quote("a'b'c"), r#"'a'\''b'\''c'"#);
        assert_eq!(quote(""), "''");
    }

    #[test]
    fn ssh_runner_construction_fails_closed_without_host() {
        let s = DeploySpec {
            host: None,
            ..spec()
        };
        let e = SshRunner::new(&s).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        // docker-ssh without host is a config error — zero remote calls.
        // `over` is the neutral constructor for self-over-ssh wiring.
        let neutral = SshRunner::over(&s);
        let argv = ssh_argv(&neutral.spec, "true");
        assert_eq!(argv[7], "factory@");
    }

    #[test]
    fn ssh_spawn_wraps_the_whole_ssh_argv_in_timeout() {
        // First live docker-ssh round-trip (2026-12-03) regression: the old
        // wiring spawned `ssh -k 5 30 …` (timeout flags inside ssh's argv),
        // so ssh read `-k` as agent-forward-confirm and `5` as the HOSTNAME —
        // `ssh: connect to host 0.0.0.5 port 22: Connection timed out`.
        let cmd = "mkdir -p /opt/discord-bot/src";
        let (program, args) = ssh_spawn_argv(&spec(), cmd, DEFAULT_TIMEOUT_MS);
        assert_eq!(program, "timeout");
        let mut want = timeout_prefix(DEFAULT_TIMEOUT_MS);
        want.extend(ssh_argv(&spec(), cmd));
        assert_eq!(args, want);
        // wrapper-first: after `-k 5 <secs>` comes `ssh`, never a bare
        // number that ssh could parse as a hostname (0.0.0.5).
        assert_eq!(args[3], "ssh");
        assert_eq!(args.last().unwrap(), cmd);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_runner_captures_streams_and_exit_code() {
        let r = LocalRunner.run("printf out; printf err 1>&2; exit 3", None, 5_000);
        assert_eq!(r.code, Some(3));
        assert_eq!(r.stdout, "out");
        assert!(r.stderr.contains("err"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_runner_delivers_stdin_payload() {
        let r = LocalRunner.run("cat", Some("hello payload"), 5_000);
        assert_eq!(r.code, Some(0));
        assert_eq!(r.stdout, "hello payload");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_runner_timeout_reports_none() {
        let r = LocalRunner.run("sleep 30", None, 1_000);
        assert_eq!(r.code, None); // timeout ⇒ remote-failure semantics
    }
}

/// Serializes tests that mutate process env (test threads share it).
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// In-process scripted [`Runner`] for unit tests (the old Node fake-runner
/// precedent): records (cmd, stdin, timeout_ms) per call and replays
/// scripted [`Run`]s in order.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    #[derive(Default)]
    pub struct FakeRunner {
        steps: RefCell<VecDeque<Run>>,
        calls: RefCell<Vec<(String, Option<String>, u64)>>,
    }

    impl FakeRunner {
        pub fn new() -> FakeRunner {
            FakeRunner::default()
        }
        pub fn enqueue(&self, r: Run) -> &FakeRunner {
            self.steps.borrow_mut().push_back(r);
            self
        }
        pub fn enqueue_ok(&self, stdout: impl Into<String>) -> &FakeRunner {
            self.enqueue(Run {
                code: Some(0),
                stdout: stdout.into(),
                stderr: String::new(),
            })
        }
        pub fn enqueue_fail(&self, stderr: impl Into<String>) -> &FakeRunner {
            self.enqueue(Run {
                code: Some(1),
                stdout: String::new(),
                stderr: stderr.into(),
            })
        }
        /// Killed / timed-out command: `code: None` (remote-failure semantics).
        pub fn enqueue_timeout(&self) -> &FakeRunner {
            self.enqueue(Run {
                code: None,
                stdout: String::new(),
                stderr: "timed out".into(),
            })
        }
        pub fn calls(&self) -> Vec<(String, Option<String>, u64)> {
            self.calls.borrow().clone()
        }
        pub fn cmds(&self) -> Vec<String> {
            self.calls.borrow().iter().map(|c| c.0.clone()).collect()
        }
    }

    impl Runner for FakeRunner {
        fn run(&self, cmd: &str, stdin: Option<&str>, timeout_ms: u64) -> Run {
            self.calls
                .borrow_mut()
                .push((cmd.to_string(), stdin.map(str::to_string), timeout_ms));
            self.steps
                .borrow_mut()
                .pop_front()
                .expect("FakeRunner: scripted steps exhausted")
        }
    }
}
