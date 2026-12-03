//! The docker-ssh deploy driver (port of scripts/deploy.js at 4c75b7bc:).
//!
//! Every remote step runs through the [`Runner`] seam as ONE string
//! argument; unit tests fake it in-process. Exit-code contract: 0 ok;
//! 1 a remote command failed (a timeout/kill — `code: None` — lands here
//! too); 2 config/preflight (host unset, bad ref/sha, missing clone/sha/
//! image, nothing to roll back) — always with ZERO remote calls.

use serde::{Deserialize, Serialize};

use crate::config::{resolve_actor, ConfigError, DeploySpec};
use crate::ssh::{
    detail, quote, Run, Runner, BUILD_TIMEOUT_MS, COMPOSE_TIMEOUT_MS, DEFAULT_TIMEOUT_MS,
    FETCH_TIMEOUT_MS,
};

/// The host-side GitHub deploy key the build bootstraps (remote `~` stays
/// literal — the remote sh expands it).
pub const GITHUB_KEY: &str = "~/.ssh/factory_github_deploy_ed25519";
/// History file inside the deploy dir (append-only truth, both drivers).
pub const HISTORY_FILE: &str = ".deploy-history";

/// Failure taxonomy with the old deploy.js exit mapping baked in.
#[derive(Debug, thiserror::Error)]
pub enum DeployError {
    /// Config failure (e.g. DEPLOY_HOST unset) — exit 2, zero remote calls.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Preflight refusal (sha/image/clone/ref/history) — exit 2.
    #[error("preflight: {0}")]
    Preflight(String),
    /// A remote command failed; `code: None` = timed out / killed.
    #[error("{step} failed (code {code:?}): {detail}")]
    Remote {
        step: String,
        code: Option<i32>,
        detail: String,
    },
}

impl DeployError {
    /// CLI exit code: 1 remote failure, 2 config/preflight.
    pub fn exit_code(&self) -> i32 {
        match self {
            DeployError::Remote { .. } => 1,
            DeployError::Config(_) | DeployError::Preflight(_) => 2,
        }
    }
}

/// One deployed container as reported by `docker inspect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Container {
    pub svc: String,
    pub cid: String,
    /// The image REF the container runs (`Config.Image` — the tag).
    pub image_ref: String,
    pub status: String,
}

/// Machine-readable result of build/deploy/rollback (stdout lines are the
/// scheduler contract; this struct is the typed mirror of the same truth).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployOutputs {
    pub sha: String,
    pub short: String,
    pub image: String,
    pub containers: Vec<Container>,
    pub digest: String,
}

/// One append-only `.deploy-history` entry. Field order is FIXED (plan §c
/// file formats) and shared by both drivers — serde emits declaration
/// order, and the rollback parser tolerates a truncated tail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub ts: String,
    pub sha: String,
    pub short: String,
    pub image: String,
    pub actor: String,
    pub action: String,
}

/// Serialize one history entry (field order = contract order).
pub fn history_entry_json(e: &HistoryEntry) -> String {
    serde_json::to_string(e).expect("HistoryEntry always serializes")
}

/// Parse append-only JSON-lines history, tolerating a truncated tail line.
pub fn parse_history(text: &str) -> Vec<HistoryEntry> {
    text.split('\n')
        .filter_map(|line| {
            let t = line.trim();
            if !t.starts_with('{') {
                return None;
            }
            serde_json::from_str::<HistoryEntry>(t).ok()
        })
        .collect()
}

/// RFC3339 UTC millisecond timestamp (old `new Date().toISOString()`).
pub fn now_ts() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn is_hex(s: &str) -> bool {
    !s.is_empty() && s.len() <= 40 && s.chars().all(|c| c.is_ascii_hexdigit())
}
fn is_hex_n(s: &str, n: usize) -> bool {
    s.len() == n && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Old REF_RE: `^[A-Za-z0-9][A-Za-z0-9._/-]*$`.
fn ref_name_ok(r: &str) -> bool {
    let mut bytes = r.bytes();
    match bytes.next() {
        Some(b) if b.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
}

/// Git host derived from `repo_url` for the known_hosts seed step:
/// scp-style `git@HOST:path`, URL forms, else the github.com default
/// (old deploy.js gitHost).
pub fn git_host(repo_url: &str) -> String {
    if let Some(colon) = repo_url.find(':') {
        let prefix = &repo_url[..colon];
        if let Some(at) = prefix.rfind('@') {
            let user = &prefix[..at];
            let host = &prefix[at + 1..];
            if !user.is_empty()
                && !user.contains('/')
                && !user.chars().any(char::is_whitespace)
                && !host.is_empty()
                && !host.contains('/')
                && !host.contains(':')
                && !host.chars().any(char::is_whitespace)
            {
                return host.to_string();
            }
        }
    }
    if let Some(rest) = repo_url
        .strip_prefix("ssh://")
        .or_else(|| repo_url.strip_prefix("https://"))
    {
        let authority = rest.split('/').next().unwrap_or("");
        let hostpart = authority
            .rfind('@')
            .map(|i| &authority[i + 1..])
            .unwrap_or(authority);
        let host = hostpart.split(':').next().unwrap_or("");
        if !host.is_empty() {
            return host.to_string();
        }
    }
    "github.com".to_string()
}

/// Bare-clone name under `<dir>/src/` derived from `repo_url` (last path
/// segment, `.git` stripped, unsafe chars folded to `-`; the old script
/// hardcoded `bot.git` — the registry-driven port derives instead).
pub fn repo_name(repo_url: &str) -> String {
    let last = repo_url.rsplit(['/', ':']).next().unwrap_or("");
    let stem = last.strip_suffix(".git").unwrap_or(last);
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." {
        "repo".to_string()
    } else {
        cleaned
    }
}

/// `{{.Id}} {{.State.Status}} {{.Image}} {{.Config.Image}} {{…service}}`
/// — the docker inspect format the CONTAINER/DIGEST lines are built from.
pub const INSPECT_FMT: &str = "{{.Id}} {{.State.Status}} {{.Image}} {{.Config.Image}} {{index .Config.Labels \"com.docker.compose.service\"}}";

/// Parse the stdout machine-line tail: the LAST three lines must be exactly
/// `SHA=` / `SHORT=` / `IMAGE=` (the scheduler parses this tail; nothing may
/// be emitted after it).
pub fn parse_machine_tail(lines: &[String]) -> Option<(String, String, String)> {
    let n = lines.len();
    if n < 3 {
        return None;
    }
    let sha = lines[n - 3].strip_prefix("SHA=")?.trim().to_string();
    let short = lines[n - 2].strip_prefix("SHORT=")?.trim().to_string();
    let image = lines[n - 1].strip_prefix("IMAGE=")?.trim().to_string();
    Some((sha, short, image))
}

fn machine_tail_guard(
    emitted: &[String],
    sha: &str,
    short: &str,
    image: &str,
) -> Result<(), DeployError> {
    let want = [
        format!("SHA={sha}"),
        format!("SHORT={short}"),
        format!("IMAGE={image}"),
    ];
    let n = emitted.len();
    let bad = n < 3 || emitted[n - 3..] != want;
    if bad {
        return Err(DeployError::Remote {
            step: "machine-line tail".into(),
            code: Some(0),
            detail: format!(
                "stdout tail must end with SHA=/SHORT=/IMAGE=, got: {}",
                emitted
                    .iter()
                    .rev()
                    .take(5)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(" | ")
            ),
        });
    }
    Ok(())
}

/// Append one history entry remotely (one-line printf `>>`; the file is
/// append-only truth shared by both drivers).
fn append_history(runner: &dyn Runner, dir: &str, entry: &HistoryEntry) -> Result<(), DeployError> {
    let json = history_entry_json(entry);
    run_checked(
        runner,
        "append .deploy-history",
        &format!("printf '%s\\n' {} >> {dir}/{HISTORY_FILE}", quote(&json)),
        DEFAULT_TIMEOUT_MS,
    )?;
    Ok(())
}

pub(crate) fn run_checked(
    runner: &dyn Runner,
    step: &str,
    cmd: &str,
    timeout_ms: u64,
) -> Result<Run, DeployError> {
    let r = runner.run(cmd, None, timeout_ms);
    if r.code != Some(0) {
        return Err(DeployError::Remote {
            step: step.to_string(),
            code: r.code,
            detail: detail(&r),
        });
    }
    Ok(r)
}

pub(crate) fn preflight(msg: impl Into<String>) -> DeployError {
    DeployError::Preflight(msg.into())
}

/// `build [ref]` — idempotent host bootstrap (deploy key, ssh config,
/// bare clone + origin, known_hosts seed), fetch, resolve `ref` to a FULL
/// sha from REAL GitHub refs (remote-trip chain, `--verify` on every form
/// so missed forms never echo back), extract the tree via `archive | tar`,
/// docker build `<image_repo>:sha-<short7>` host-local (never pushed).
/// stdout ends with the machine tail SHA= / SHORT= / IMAGE=.
pub fn build_ref(
    runner: &dyn Runner,
    spec: &DeploySpec,
    ref_name: &str,
    out: &mut dyn FnMut(&str),
) -> Result<DeployOutputs, DeployError> {
    spec.validate()?; // exit 2, zero remote calls
    if !ref_name_ok(ref_name) {
        return Err(preflight(format!(
            "invalid ref {ref_name:?} — expected a plain branch/sha name"
        )));
    }
    let dir = &spec.dir;
    let clone = format!("{dir}/src/{}.git", repo_name(&spec.repo_url));
    let mut emitted: Vec<String> = Vec::new();
    let mut emit = |line: &str| {
        emitted.push(line.to_string());
        out(line);
    };

    run_checked(
        runner,
        "mkdir src",
        &format!("mkdir -p {dir}/src"),
        DEFAULT_TIMEOUT_MS,
    )?;

    // GitHub deploy key bootstrap: generate once, wire ~/.ssh/config
    // idempotently (grep instead of failing — a re-deploy must not clobber
    // a hand-added key).
    run_checked(
        runner,
        "ssh-keygen",
        &format!("test -f {GITHUB_KEY} || ssh-keygen -t ed25519 -N '' -C factory-github-deploy@host -f {GITHUB_KEY}"),
        DEFAULT_TIMEOUT_MS,
    )?;
    run_checked(
        runner,
        "ssh config",
        &format!("grep -q github.com ~/.ssh/config 2>/dev/null || {{ printf 'Host github.com\\n  IdentityFile {GITHUB_KEY}\\n  IdentitiesOnly yes\\n' >> ~/.ssh/config && chmod 600 ~/.ssh/config; }}"),
        DEFAULT_TIMEOUT_MS,
    )?;
    run_checked(
        runner,
        "git init --bare",
        &format!("test -d {clone} || git init --bare {clone}"),
        DEFAULT_TIMEOUT_MS,
    )?;
    run_checked(
        runner,
        "remote add",
        &format!(
            "git -C {clone} remote get-url origin 2>/dev/null >/dev/null || git -C {clone} remote add origin {}",
            spec.repo_url
        ),
        DEFAULT_TIMEOUT_MS,
    )?;

    // Fresh-host seed: the git host key MUST be in factory's known_hosts
    // before fetch. NEVER fail() on keyscan trouble — warn and let fetch
    // produce the real error.
    let githost = git_host(&spec.repo_url);
    let probe = runner.run(
        &format!("grep -q {} ~/.ssh/known_hosts 2>/dev/null", quote(&githost)),
        None,
        DEFAULT_TIMEOUT_MS,
    );
    if probe.code != Some(0) {
        let seed = runner.run(
            &format!(
                "grep -q {q} ~/.ssh/known_hosts 2>/dev/null || {{ mkdir -p ~/.ssh && chmod 700 ~/.ssh; k=$(ssh-keyscan -t rsa,ecdsa,ed25519 {q} 2>/dev/null); if [ -n \"$k\" ]; then printf '%s\\n' \"$k\" >> ~/.ssh/known_hosts; else echo KEYSCAN-FAILED; fi; }}",
                q = quote(&githost)
            ),
            None,
            DEFAULT_TIMEOUT_MS,
        );
        if seed.stdout.contains("KEYSCAN-FAILED") {
            emit(&format!(
                "ERROR: ssh-keyscan {githost} returned no keys — fetch will likely fail with a host-key error"
            ));
        }
    }

    let fetch = runner.run(
        &format!("git -C {clone} fetch --prune origin"),
        None,
        FETCH_TIMEOUT_MS,
    );
    if fetch.code != Some(0) {
        // Host-key failure: the seed above could not establish the key. No
        // pubkey dump on this path — the deploy key is not the problem.
        if fetch.stderr.contains("Host key verification failed") {
            emit(&format!(
                "fetch failed (code {:?}): {}",
                fetch.code,
                detail(&fetch)
            ));
            emit(&format!(
                "HOST KEY: {githost} missing/broken in factory ~/.ssh/known_hosts (keyscan seed above failed). Check host network/DNS to {githost}, then re-run build."
            ));
            return Err(preflight(format!(
                "git fetch host-key failure for {githost} (see HOST KEY hint)"
            )));
        }
        // Almost-always cause: the public key is not in GitHub's Deploy
        // keys yet — print it + the one-time instruction.
        let pubcmd = format!("cat {GITHUB_KEY}.pub");
        let pubr = runner.run(&pubcmd, None, DEFAULT_TIMEOUT_MS);
        emit(&format!(
            "fetch failed (code {:?}): {}",
            fetch.code,
            detail(&fetch)
        ));
        emit(pubr.stdout.trim());
        emit(&format!(
            "ADD DEPLOY KEY: paste the public key above into GitHub → {} → Settings → Deploy keys (check \"Read-only\"), then re-run build.",
            spec.repo_url
        ));
        return Err(preflight(
            "git fetch auth failure — GitHub deploy key missing (see ADD DEPLOY KEY hint)",
        ));
    }

    // Ref resolution chain (one round-trip, remote-side `||`):
    // refs/remotes/origin/<ref> → refs/tags/<ref> → raw ref. `--verify` on
    // EVERY form is mandatory — plain rev-parse echoes unresolvable args
    // VERBATIM to stdout on failure, which would poison the sha read.
    let chain = format!(
        "git -C {clone} rev-parse --verify {} 2>/dev/null || git -C {clone} rev-parse --verify {} 2>/dev/null || git -C {clone} rev-parse --verify {}",
        quote(&format!("refs/remotes/origin/{ref_name}^{{commit}}")),
        quote(&format!("refs/tags/{ref_name}^{{commit}}")),
        quote(&format!("{ref_name}^{{commit}}")),
    );
    let r = runner.run(&chain, None, DEFAULT_TIMEOUT_MS);
    let sha = r.stdout.trim().to_string();
    if r.code != Some(0) || !is_hex(&sha) || sha.len() < 7 {
        let d = runner.run(
            &format!("git -C {clone} show-ref"),
            None,
            DEFAULT_TIMEOUT_MS,
        );
        emit(&format!(
            "ATTEMPTED: refs/remotes/origin/{ref_name}^{{commit}} | refs/tags/{ref_name}^{{commit}} | {ref_name}^{{commit}}"
        ));
        let dump = if d.stdout.is_empty() {
            &d.stderr
        } else {
            &d.stdout
        };
        emit(&format!("show-ref:\n{dump}"));
        return Err(preflight(format!(
            "cannot resolve ref {ref_name} — tried refs/remotes/origin/{ref_name}, refs/tags/{ref_name}, {ref_name} (show-ref dumped above)"
        )));
    }

    let r = run_checked(
        runner,
        "rev-parse --short=7",
        &format!("git -C {clone} rev-parse --short=7 {}", quote(&sha)),
        DEFAULT_TIMEOUT_MS,
    )?;
    let short = r.stdout.trim().to_string();
    if !is_hex_n(&short, 7) {
        return Err(DeployError::Remote {
            step: "rev-parse --short=7".into(),
            code: r.code,
            detail: format!("not a 7-hex abbreviation: {short:?}"),
        });
    }

    // rm -rf before extract: no stale files leak between shas.
    run_checked(
        runner,
        "work reset",
        &format!("rm -rf {dir}/src/work && mkdir -p {dir}/src/work"),
        DEFAULT_TIMEOUT_MS,
    )?;
    run_checked(
        runner,
        "archive extract",
        &format!(
            "git -C {clone} archive {} | tar -x -C {dir}/src/work",
            quote(&sha)
        ),
        DEFAULT_TIMEOUT_MS,
    )?;

    let image = format!("{}:sha-{short}", spec.image_repo);
    run_checked(
        runner,
        "docker build",
        &format!("cd {dir}/src/work && docker build --platform linux/amd64 -t {image} ."),
        BUILD_TIMEOUT_MS,
    )?;

    emit(&format!("SHA={sha}"));
    emit(&format!("SHORT={short}"));
    emit(&format!("IMAGE={image}"));
    machine_tail_guard(&emitted, &sha, &short, &image)?;

    Ok(DeployOutputs {
        sha,
        short,
        image,
        containers: Vec::new(),
        digest: String::new(),
    })
}

/// `deploy <sha>` — resolve the sha (fetch-on-miss), re-extract the tree,
/// refresh the host compose file + the shipped classifier from the deployed
/// sha's tree, require the built tag (loud exit 2 'run build first'),
/// write the ONE-line `.deploy-env`, `docker compose up -d --no-build
/// --remove-orphans`, report CONTAINER/DIGEST lines, append a history
/// entry (action "deploy").
pub fn deploy_sha(
    runner: &dyn Runner,
    spec: &DeploySpec,
    sha: &str,
    out: &mut dyn FnMut(&str),
) -> Result<DeployOutputs, DeployError> {
    deploy_core(runner, spec, sha, None, "deploy", out)
}

fn deploy_core(
    runner: &dyn Runner,
    spec: &DeploySpec,
    sha: &str,
    image_override: Option<&str>,
    action: &str,
    out: &mut dyn FnMut(&str),
) -> Result<DeployOutputs, DeployError> {
    spec.validate()?; // exit 2, zero remote calls
    if !is_hex(sha) || sha.len() < 7 {
        return Err(preflight(format!(
            "invalid sha {sha:?} — expected 7-40 hex (scheduler passes the full sha from build)"
        )));
    }
    let dir = &spec.dir;
    let clone = format!("{dir}/src/{}.git", repo_name(&spec.repo_url));
    let actor = resolve_actor(spec);
    let mut emitted: Vec<String> = Vec::new();
    let mut emit = |line: &str| {
        emitted.push(line.to_string());
        out(line);
    };

    // Fresh-host preflight: deploying against a host that never built gets
    // the loud exit-2 hint, not a code-128 surprise.
    let r = runner.run(&format!("test -d {clone}"), None, DEFAULT_TIMEOUT_MS);
    if r.code != Some(0) {
        return Err(preflight(format!(
            "host clone {clone} missing — run build <ref> first"
        )));
    }
    // Local-first lookup; fetch only when the object is unknown to the clone.
    run_checked(
        runner,
        "cat-file/fetch",
        &format!(
            "git -C {clone} cat-file -e {} 2>/dev/null || git -C {clone} fetch --prune origin",
            quote(&format!("{sha}^{{commit}}"))
        ),
        FETCH_TIMEOUT_MS,
    )?;
    let guard = runner.run(
        &format!(
            "git -C {clone} cat-file -e {}",
            quote(&format!("{sha}^{{commit}}"))
        ),
        None,
        DEFAULT_TIMEOUT_MS,
    );
    if guard.code != Some(0) {
        return Err(preflight(format!(
            "sha {sha} not on the host clone — run build <ref> first"
        )));
    }

    let r = run_checked(
        runner,
        "rev-parse full sha",
        &format!(
            "git -C {clone} rev-parse {}",
            quote(&format!("{sha}^{{commit}}"))
        ),
        DEFAULT_TIMEOUT_MS,
    )?;
    let full = r.stdout.trim().to_string();
    if !is_hex(&full) || full.len() < 7 {
        return Err(DeployError::Remote {
            step: "rev-parse full sha".into(),
            code: r.code,
            detail: format!("stdout is not 7-40 hex: {full:?}"),
        });
    }
    let r = run_checked(
        runner,
        "rev-parse --short=7",
        &format!("git -C {clone} rev-parse --short=7 {}", quote(&full)),
        DEFAULT_TIMEOUT_MS,
    )?;
    let short = r.stdout.trim().to_string();
    if !is_hex_n(&short, 7) {
        return Err(DeployError::Remote {
            step: "rev-parse --short=7".into(),
            code: r.code,
            detail: format!("not a 7-hex abbreviation: {short:?}"),
        });
    }
    let tag = image_override
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}:sha-{short}", spec.image_repo));

    run_checked(
        runner,
        "work reset",
        &format!("rm -rf {dir}/src/work && mkdir -p {dir}/src/work"),
        DEFAULT_TIMEOUT_MS,
    )?;
    run_checked(
        runner,
        "archive extract",
        &format!(
            "git -C {clone} archive {} | tar -x -C {dir}/src/work",
            quote(&full)
        ),
        DEFAULT_TIMEOUT_MS,
    )?;
    // The host compose file + the shipped classifier always match the
    // deployed sha's tree (this cp is how deploy-host-logs.sh reaches the
    // host — never a stale copy).
    run_checked(
        runner,
        "cp compose",
        &format!("cp {dir}/src/work/docker-compose.yml {dir}/docker-compose.yml"),
        DEFAULT_TIMEOUT_MS,
    )?;
    run_checked(
        runner,
        "cp deploy-host-logs.sh",
        &format!("cp {dir}/src/work/scripts/deploy-host-logs.sh {dir}/deploy-host-logs.sh"),
        DEFAULT_TIMEOUT_MS,
    )?;

    let r = runner.run(
        &format!("docker image inspect {tag} >/dev/null 2>&1"),
        None,
        DEFAULT_TIMEOUT_MS,
    );
    if r.code != Some(0) {
        return Err(preflight(format!(
            "image {tag} not built on host — run build <ref> first"
        )));
    }

    // .deploy-env: exactly ONE line — the compose --env-file interpolation
    // source for ${BOT_IMAGE:-…}. Single-key by design so hand-added
    // secrets can never be clobbered by another deploy.
    run_checked(
        runner,
        "write .deploy-env",
        &format!("printf 'BOT_IMAGE={tag}\\n' > {dir}/.deploy-env"),
        DEFAULT_TIMEOUT_MS,
    )?;
    run_checked(
        runner,
        "compose up",
        &format!(
            "cd {dir} && docker compose --env-file .deploy-env up -d --no-build --remove-orphans"
        ),
        COMPOSE_TIMEOUT_MS,
    )?;
    let r = run_checked(
        runner,
        "compose ps -q",
        &format!("cd {dir} && docker compose --env-file .deploy-env ps -q"),
        DEFAULT_TIMEOUT_MS,
    )?;
    let ids: Vec<String> = r
        .stdout
        .split('\n')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if ids.is_empty() {
        return Err(DeployError::Remote {
            step: "compose ps -q".into(),
            code: r.code,
            detail: "no container ids".into(),
        });
    }
    let r = run_checked(
        runner,
        "docker inspect",
        &format!("docker inspect -f {} {}", quote(INSPECT_FMT), ids.join(" ")),
        DEFAULT_TIMEOUT_MS,
    )?;
    let mut containers: Vec<Container> = Vec::new();
    let mut digest = String::new();
    for line in r.stdout.split('\n') {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() != 5 {
            continue;
        }
        let (cid, status, image_id, image_ref, svc) = (f[0], f[1], f[2], f[3], f[4]);
        containers.push(Container {
            svc: svc.to_string(),
            cid: cid.to_string(),
            image_ref: image_ref.to_string(),
            status: status.to_string(),
        });
        if digest.is_empty() {
            // same image across services; the sha256 id IS the running digest
            digest = image_id.to_string();
        }
    }
    for c in &containers {
        emit(&format!("CONTAINER {} {} {}", c.svc, c.cid, c.image_ref));
    }
    if !digest.is_empty() {
        emit(&format!("DIGEST {digest}"));
    }

    append_history(
        runner,
        dir,
        &HistoryEntry {
            ts: now_ts(),
            sha: full.clone(),
            short: short.clone(),
            image: tag.clone(),
            actor,
            action: action.to_string(),
        },
    )?;
    Ok(DeployOutputs {
        sha: full,
        short,
        image: tag,
        containers,
        digest,
    })
}

/// `rollback` — target = second-to-last `.deploy-history` entry (the one
/// before the current): rollbacks bounce deterministically between the two
/// shas while history stays append-only truth. Missing/too-short history ⇒
/// exit 2. Re-runs the deploy sequence with the target's image (no rebuild)
/// and appends an action:"rollback" entry. History is read whole so a
/// truncated last line only drops that line, never the bounce pair.
pub fn rollback(
    runner: &dyn Runner,
    spec: &DeploySpec,
    out: &mut dyn FnMut(&str),
) -> Result<DeployOutputs, DeployError> {
    spec.validate()?; // exit 2, zero remote calls
    let dir = &spec.dir;
    let r = runner.run(
        &format!("cat {dir}/{HISTORY_FILE}"),
        None,
        DEFAULT_TIMEOUT_MS,
    );
    if r.code != Some(0) {
        return Err(preflight(format!(
            "nothing to roll back to ({dir}/{HISTORY_FILE} missing)"
        )));
    }
    let entries = parse_history(&r.stdout);
    if entries.len() < 2 {
        return Err(preflight(
            "nothing to roll back to (fewer than 2 history entries)",
        ));
    }
    let target = &entries[entries.len() - 2];
    deploy_core(
        runner,
        spec,
        &target.sha,
        Some(&target.image),
        "rollback",
        out,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Driver;
    use crate::ssh::fake::FakeRunner;
    use crate::ssh::Run;

    fn spec() -> DeploySpec {
        DeploySpec {
            driver: Driver::DockerSsh,
            host: Some("deploy.example".into()),
            user: "factory".into(),
            key_path: "/home/me/.ssh/factory_deploy_ed25519".into(),
            dir: "/opt/discord-bot".into(),
            repo_url: "git@github.com:Ajohnson-1/discord-bot.git".into(),
            image_repo: "ghcr.io/ajohnson-1/discord-bot".into(),
            base_branch: "master".into(),
            deploy_actor: Some("tester".into()),
        }
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    /// Script the build() success path up to the rev-parse chain result.
    fn script_build(f: &FakeRunner, short: &str) {
        for _ in 0..5 {
            f.enqueue_ok(""); // mkdir, keygen, ssh config, init --bare, remote add
        }
        f.enqueue_ok(""); // known_hosts probe hit → no keyscan seed
        f.enqueue_ok(""); // fetch
        f.enqueue_ok(format!("{SHA}\n")); // rev-parse chain
        f.enqueue_ok(format!("{short}\n")); // --short=7
        f.enqueue_ok(""); // work reset
        f.enqueue_ok(""); // archive extract
        f.enqueue_ok("Successfully tagged …"); // docker build
    }

    #[test]
    fn build_happy_emits_machine_tail_last_and_scripts_exact_sequence() {
        let f = FakeRunner::new();
        script_build(&f, "0123456");
        let mut lines: Vec<String> = Vec::new();
        let o = build_ref(&f, &spec(), "master", &mut |l| lines.push(l.to_string())).unwrap();
        assert_eq!(o.sha, SHA);
        assert_eq!(o.short, "0123456");
        assert_eq!(o.image, "ghcr.io/ajohnson-1/discord-bot:sha-0123456");
        assert_eq!(
            lines.last().unwrap(),
            "IMAGE=ghcr.io/ajohnson-1/discord-bot:sha-0123456"
        );
        assert_eq!(
            parse_machine_tail(&lines),
            Some((SHA.into(), "0123456".into(), o.image.clone()))
        );
        let cmds = f.cmds();
        assert_eq!(cmds[0], "mkdir -p /opt/discord-bot/src");
        assert!(cmds[1]
            .starts_with("test -f ~/.ssh/factory_github_deploy_ed25519 || ssh-keygen -t ed25519"));
        assert!(cmds[2].contains("printf 'Host github.com"));
        assert!(cmds[3].contains("|| git init --bare /opt/discord-bot/src/discord-bot.git"));
        assert!(cmds[4].contains("|| git -C /opt/discord-bot/src/discord-bot.git remote add origin git@github.com:Ajohnson-1/discord-bot.git"));
        assert!(cmds[5].starts_with("grep -q 'github.com' ~/.ssh/known_hosts"));
        assert_eq!(
            cmds[6],
            "git -C /opt/discord-bot/src/discord-bot.git fetch --prune origin"
        );
        assert!(cmds[7].contains("rev-parse --verify 'refs/remotes/origin/master^{commit}'"));
        assert!(cmds[7].contains("'refs/tags/master^{commit}'"));
        assert!(cmds[7].contains("'master^{commit}'"));
        assert!(cmds[8].contains(&format!("rev-parse --short=7 '{SHA}'")));
        assert_eq!(
            cmds[9],
            "rm -rf /opt/discord-bot/src/work && mkdir -p /opt/discord-bot/src/work"
        );
        assert!(cmds[10].starts_with(&format!(
            "git -C /opt/discord-bot/src/discord-bot.git archive '{SHA}' | tar -x"
        )));
        assert!(cmds[11].starts_with("cd /opt/discord-bot/src/work && docker build --platform linux/amd64 -t ghcr.io/ajohnson-1/discord-bot:sha-0123456 ."));
        assert_eq!(cmds.len(), 12); // probe hit → no keyscan seed call
        let calls = f.calls();
        assert_eq!(calls[6].2, FETCH_TIMEOUT_MS); // fetch 120 s
        assert_eq!(calls[11].2, BUILD_TIMEOUT_MS); // docker build 30 min
    }

    #[test]
    fn build_fresh_host_seeds_known_hosts_after_failed_probe() {
        let f = FakeRunner::new();
        for _ in 0..5 {
            f.enqueue_ok("");
        }
        f.enqueue_fail(""); // probe miss
        f.enqueue_ok("hostkey line"); // seed append
        f.enqueue_ok(""); // fetch
        f.enqueue_ok(SHA.to_string());
        f.enqueue_ok("0123456");
        f.enqueue_ok("");
        f.enqueue_ok("");
        f.enqueue_ok("");
        let mut sink = |_l: &str| {};
        let o = build_ref(&f, &spec(), "master", &mut sink).unwrap();
        assert_eq!(o.short, "0123456");
        let cmds = f.cmds();
        assert_eq!(cmds.len(), 13);
        assert!(cmds[6].contains("ssh-keyscan -t rsa,ecdsa,ed25519 'github.com'"));
        assert!(cmds[6].contains(">> ~/.ssh/known_hosts"));
    }

    #[test]
    fn build_fetch_host_key_failure_exits_2_without_pubkey_dump() {
        let f = FakeRunner::new();
        for _ in 0..6 {
            f.enqueue_ok("");
        }
        f.enqueue(Run {
            code: Some(128),
            stdout: String::new(),
            stderr: "git@github.com: Permission denied\nHost key verification failed.\n".into(),
        });
        let mut lines: Vec<String> = Vec::new();
        let e = build_ref(&f, &spec(), "master", &mut |l| lines.push(l.to_string())).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("host-key failure for github.com"));
        assert!(lines.iter().any(|l| l.starts_with("HOST KEY: github.com")));
        assert!(!lines.iter().any(|l| l.contains("ADD DEPLOY KEY"))); // no pubkey dump here
        assert!(!f.cmds().iter().any(|c| c.contains(".pub")));
    }

    #[test]
    fn build_fetch_auth_failure_prints_pubkey_and_deploy_key_hint() {
        let f = FakeRunner::new();
        for _ in 0..6 {
            f.enqueue_ok("");
        }
        f.enqueue(Run {
            code: Some(128),
            stdout: String::new(),
            stderr: "git@github.com: Permission denied (publickey).".into(),
        });
        f.enqueue_ok("ssh-ed25519 AAAA… factory-github-deploy@host\n");
        let mut lines: Vec<String> = Vec::new();
        let e = build_ref(&f, &spec(), "master", &mut |l| lines.push(l.to_string())).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(lines.iter().any(|l| l.contains("ssh-ed25519 AAAA")));
        assert!(lines
            .iter()
            .any(|l| l.contains("ADD DEPLOY KEY: paste the public key above into GitHub → git@github.com:Ajohnson-1/discord-bot.git")));
    }

    #[test]
    fn build_unknown_ref_exits_2_and_dumps_show_ref() {
        let f = FakeRunner::new();
        for _ in 0..7 {
            f.enqueue_ok("");
        }
        f.enqueue(Run {
            code: Some(128),
            stdout: String::new(),
            stderr: "fatal: Needed a single revision".into(),
        }); // chain all-miss
        f.enqueue_ok("deadbeef refs/remotes/origin/master\n"); // show-ref
        let mut lines: Vec<String> = Vec::new();
        let e = build_ref(&f, &spec(), "nosuch", &mut |l| lines.push(l.to_string())).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(lines
            .iter()
            .any(|l| l == "ATTEMPTED: refs/remotes/origin/nosuch^{commit} | refs/tags/nosuch^{commit} | nosuch^{commit}"));
        assert!(lines
            .iter()
            .any(|l| l.contains("deadbeef refs/remotes/origin/master")));
        // nothing downstream ran: no short/archive/docker commands
        assert!(!f.cmds().iter().any(|c| c.contains("docker")));
    }

    #[test]
    fn build_invalid_ref_name_is_config_error_zero_calls() {
        let f = FakeRunner::new();
        let mut sink = |_l: &str| {};
        let e = build_ref(&f, &spec(), "; rm -rf /", &mut sink).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(matches!(e, DeployError::Preflight(_)));
        assert_eq!(f.calls().len(), 0);
    }

    #[test]
    fn build_timeout_is_remote_failure_exit_1() {
        let f = FakeRunner::new();
        // docker build is the 12th command: mkdir, keygen, ssh config,
        // init --bare, remote add, known_hosts probe (ok ⇒ no seed), fetch,
        // ref chain, --short=7, work reset, archive
        for _ in 0..7 {
            f.enqueue_ok("");
        }
        f.enqueue_ok(format!("{SHA}\n")); // ref chain resolves
        f.enqueue_ok("0123456\n"); // --short=7
        f.enqueue_ok(""); // work reset
        f.enqueue_ok(""); // archive extract
        f.enqueue_timeout(); // docker build killed
        let mut sink = |_l: &str| {};
        let e = build_ref(&f, &spec(), "master", &mut sink).unwrap_err();
        match &e {
            DeployError::Remote { step, code, .. } => {
                assert_eq!(step, "docker build");
                assert_eq!(*code, None); // timed out/kill ⇒ code None ⇒ remote failure
            }
            other => panic!("expected Remote, got {other:?}"),
        }
        assert_eq!(e.exit_code(), 1);
    }

    #[test]
    fn docker_ssh_without_host_is_config_error_zero_calls() {
        let f = FakeRunner::new();
        let s = DeploySpec {
            host: None,
            ..spec()
        };
        let mut sink = |_l: &str| {};
        for e in [
            build_ref(&f, &s, "master", &mut sink).unwrap_err(),
            deploy_sha(&f, &s, SHA, &mut sink).unwrap_err(),
            rollback(&f, &s, &mut sink).unwrap_err(),
        ] {
            assert_eq!(e.exit_code(), 2);
            assert!(matches!(e, DeployError::Config(_)));
            assert!(e.to_string().contains("DEPLOY_HOST unset"));
        }
        assert_eq!(f.calls().len(), 0); // zero remote calls on the config path
    }

    /// Script the first `steps` (1..=13) commands of deploy_core's
    /// fixed production sequence: test-d clone → cat-file||fetch →
    /// re-cat-file guard → rev-parse full → --short=7 → work reset →
    /// archive → cp compose → cp deploy-host-logs.sh → image inspect →
    /// .deploy-env → compose up → compose ps -q.
    fn script_deploy_prefix(f: &FakeRunner, full: &str, short: &str, steps: usize) {
        let ok = |stdout: String| Run {
            code: Some(0),
            stdout,
            stderr: String::new(),
        };
        let scripted = vec![
            ok(String::new()),             // test -d clone
            ok(String::new()),             // cat-file || fetch
            ok(String::new()),             // re-cat-file guard
            ok(format!("{full}\n")),       // rev-parse full
            ok(format!("{short}\n")),      // --short=7
            ok(String::new()),             // work reset
            ok(String::new()),             // archive extract
            ok(String::new()),             // cp compose
            ok(String::new()),             // cp deploy-host-logs.sh
            ok(String::new()),             // docker image inspect
            ok(String::new()),             // printf .deploy-env
            ok(String::new()),             // compose up
            ok("aaa111\nbbb222\n".into()), // compose ps -q
        ];
        for r in scripted.into_iter().take(steps) {
            f.enqueue(r);
        }
    }

    /// Script deploy up to compose ps ids.
    fn script_deploy(f: &FakeRunner, full: &str, short: &str, _tag: &str) {
        script_deploy_prefix(f, full, short, 13);
    }

    #[test]
    fn deploy_happy_emits_containers_digest_and_appends_history() {
        let f = FakeRunner::new();
        script_deploy(
            &f,
            SHA,
            "0123456",
            "ghcr.io/ajohnson-1/discord-bot:sha-0123456",
        );
        f.enqueue_ok("cidA running sha256:aaa docker-ref/beat worker\n");
        f.enqueue_ok(""); // history append
        let mut lines: Vec<String> = Vec::new();
        let o = deploy_sha(&f, &spec(), "0123456", &mut |l| lines.push(l.to_string())).unwrap();
        assert_eq!(o.sha, SHA);
        assert_eq!(o.short, "0123456");
        assert_eq!(o.containers.len(), 1);
        assert_eq!(o.containers[0].svc, "worker");
        assert_eq!(o.digest, "sha256:aaa");
        assert_eq!(
            lines,
            vec![
                "CONTAINER worker cidA docker-ref/beat".to_string(),
                "DIGEST sha256:aaa".to_string(),
            ]
        );
        let cmds = f.cmds();
        let append = cmds.last().unwrap();
        assert!(append.starts_with("printf '%s\\n' '"));
        assert!(append.ends_with(">> /opt/discord-bot/.deploy-history"));
        // the history entry itself is pure JSON (single quotes would be
        // escaped by quote() — none here): parse the printf payload back
        let json = append
            .strip_prefix("printf '%s\\n' ")
            .unwrap()
            .split(" >> ")
            .next()
            .unwrap()
            .trim_matches('\'');
        let e: HistoryEntry = serde_json::from_str(json).unwrap();
        assert_eq!(e.sha, SHA);
        assert_eq!(e.image, "ghcr.io/ajohnson-1/discord-bot:sha-0123456");
        assert_eq!(e.actor, "tester");
        assert_eq!(e.action, "deploy");
        assert!(json.starts_with("{\"ts\":")); // field order ts-first
                                               // local-first lookup with fetch fallback is ONE compound command
        assert!(cmds[1].contains("cat-file -e '0123456^{commit}' 2>/dev/null || git -C"));
        assert_eq!(f.calls()[12].2, DEFAULT_TIMEOUT_MS);
        assert_eq!(f.calls()[11].2, COMPOSE_TIMEOUT_MS); // compose up 120 s
    }

    #[test]
    fn deploy_fetch_on_miss_path_taken() {
        let f = FakeRunner::new();
        f.enqueue_ok(""); // clone present
        f.enqueue(Run {
            code: Some(0), // cat-file FAILED but the `|| fetch` rescued it
            stdout: String::new(),
            stderr: "Fetched 4090 objects".into(),
        });
        f.enqueue_ok(""); // re-cat-file now passes
        script_deploy_missing_head(&f);
        f.enqueue_ok("cid1 running img1 ref1 worker\n");
        f.enqueue_ok("");
        let mut sink = |_l: &str| {};
        let o = deploy_sha(&f, &spec(), SHA, &mut sink).unwrap();
        assert_eq!(o.containers.len(), 1);
        let cmds = f.cmds();
        assert!(cmds[1].contains("cat-file") && cmds[1].contains("fetch --prune origin"));
        assert_eq!(f.calls()[1].2, FETCH_TIMEOUT_MS);
    }

    fn script_deploy_missing_head(f: &FakeRunner) {
        f.enqueue_ok(format!("{SHA}\n")); // rev-parse full
        f.enqueue_ok("0123456\n"); // --short=7
        for _ in 0..7 {
            f.enqueue_ok(""); // work reset…compose up
        }
        f.enqueue_ok("aaa111\n"); // compose ps -q
    }

    #[test]
    fn deploy_missing_clone_exits_2_before_any_fetch() {
        let f = FakeRunner::new();
        f.enqueue_fail(""); // test -d clone
        let mut sink = |_l: &str| {};
        let e = deploy_sha(&f, &spec(), SHA, &mut sink).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("run build <ref> first"));
        assert_eq!(f.cmds().len(), 1);
    }

    #[test]
    fn deploy_sha_missing_after_fetch_exits_2() {
        let f = FakeRunner::new();
        f.enqueue_ok(""); // clone present
        f.enqueue_ok(""); // compound ok (object present, no fetch needed)
        f.enqueue_fail("fatal: not found"); // re-cat-file guard
        let mut sink = |_l: &str| {};
        let e = deploy_sha(&f, &spec(), "0123456", &mut sink).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("not on the host clone"));
    }

    #[test]
    fn deploy_missing_image_exits_2_run_build_first() {
        let f = FakeRunner::new();
        // the inspect guard fires at step 10: script through the two cp
        // steps (1-9), then let docker image inspect fail
        script_deploy_prefix(&f, SHA, "0123456", 9);
        f.enqueue(Run {
            code: Some(1),
            stdout: String::new(),
            stderr: "Error: No such image".into(),
        }); // docker image inspect
        let mut sink = |_l: &str| {};
        let e = deploy_sha(&f, &spec(), "0123456", &mut sink).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e
            .to_string()
            .contains("not built on host — run build <ref> first"));
        // loud BEFORE compose up: nothing after inspect ran
        assert_eq!(f.cmds().len(), 10);
        assert!(!f
            .cmds()
            .iter()
            .any(|c| c.contains("compose up") || c.contains(".deploy-env")));
    }

    #[test]
    fn deploy_invalid_sha_is_exit_2_zero_calls() {
        let f = FakeRunner::new();
        let mut sink = |_l: &str| {};
        let e = deploy_sha(&f, &spec(), "not-hex", &mut sink).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert_eq!(f.calls().len(), 0);
    }

    #[test]
    fn deploy_remote_failure_carries_code_and_detail() {
        let f = FakeRunner::new();
        // compose up is step 12: script through printf .deploy-env (1-11)
        script_deploy_prefix(&f, SHA, "0123456", 11);
        f.enqueue(Run {
            code: Some(17),
            stdout: String::new(),
            stderr: "network cgroup failed".into(),
        }); // compose up
        let mut sink = |_l: &str| {};
        let e = deploy_sha(&f, &spec(), "0123456", &mut sink).unwrap_err();
        match &e {
            DeployError::Remote { step, code, detail } => {
                assert_eq!(step, "compose up");
                assert_eq!(*code, Some(17));
                assert!(detail.contains("network cgroup failed"));
            }
            other => panic!("expected Remote, got {other:?}"),
        }
        assert_eq!(e.exit_code(), 1);
        // no history entry was appended on the failed deploy
        assert_eq!(f.cmds().len(), 12);
    }

    #[test]
    fn rollback_redeploys_second_to_last_image_with_rollback_action() {
        let f = FakeRunner::new();
        let e1 = HistoryEntry {
            ts: "2026-12-01T00:00:00.000Z".into(),
            sha: "1111111111111111111111111111111111111111".into(),
            short: "1111111".into(),
            image: "ghcr.io/ajohnson-1/discord-bot:sha-1111111".into(),
            actor: "tester".into(),
            action: "deploy".into(),
        };
        let e2 = HistoryEntry {
            sha: SHA.into(),
            short: "0123456".into(),
            image: "ghcr.io/ajohnson-1/discord-bot:sha-0123456".into(),
            ..e1.clone()
        };
        f.enqueue_ok(format!(
            "{}\n{}\n",
            history_entry_json(&e1),
            history_entry_json(&e2)
        ));
        script_deploy(&f, &e1.sha, "1111111", &e1.image);
        f.enqueue_ok("cid9 running img9 ref9 worker\n");
        f.enqueue_ok("");
        let mut lines: Vec<String> = Vec::new();
        let o = rollback(&f, &spec(), &mut |l| lines.push(l.to_string())).unwrap();
        assert_eq!(o.sha, e1.sha); // the bounce target
        assert_eq!(o.image, e1.image); // the history entry's tag, no rebuild
        assert_eq!(lines[0], "CONTAINER worker cid9 ref9");
        let cmds = f.cmds();
        assert_eq!(cmds[0], "cat /opt/discord-bot/.deploy-history");
        // the image-inspect guard ran against the TARGET tag, not a fresh one
        assert!(cmds[10].contains(&format!("docker image inspect {}", e1.image)));
        let e: HistoryEntry = serde_json::from_str(printf_payload(cmds.last().unwrap())).unwrap();
        assert_eq!(e.action, "rollback"); // append-only truth records the bounce
        assert_eq!(e.image, e1.image);
    }

    fn printf_payload(cmd: &str) -> &str {
        cmd.strip_prefix("printf '%s\\n' ")
            .unwrap_or(cmd)
            .split(" >> ")
            .next()
            .unwrap()
            .trim_matches('\'')
    }

    #[test]
    fn rollback_history_missing_or_too_short_exits_2() {
        let mut sink = |_l: &str| {};
        let f = FakeRunner::new();
        f.enqueue_fail("cat: no such file");
        let e = rollback(&f, &spec(), &mut sink).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("missing"));

        let f = FakeRunner::new();
        f.enqueue_ok(format!(
            "{}\n",
            history_entry_json(&HistoryEntry {
                ts: "ts".into(),
                sha: SHA.into(),
                short: "0123456".into(),
                image: "x:sha-0123456".into(),
                actor: "a".into(),
                action: "deploy".into(),
            })
        ));
        let e = rollback(&f, &spec(), &mut sink).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("fewer than 2"));
    }

    #[test]
    fn rollback_history_tolerates_truncated_last_line() {
        let f = FakeRunner::new();
        let e1 = HistoryEntry {
            ts: "t1".into(),
            sha: "1111111111111111111111111111111111111111".into(),
            short: "1111111".into(),
            image: "ghcr.io/ajohnson-1/discord-bot:sha-1111111".into(),
            actor: "tester".into(),
            action: "deploy".into(),
        };
        let e2 = HistoryEntry {
            sha: SHA.into(),
            short: "0123456".into(),
            image: "ghcr.io/ajohnson-1/discord-bot:sha-0123456".into(),
            ..e1.clone()
        };
        // killed mid-write: the last line is truncated garbage
        f.enqueue_ok(format!(
            "{}\n{}\n{{truncated",
            history_entry_json(&e1),
            history_entry_json(&e2)
        ));
        script_deploy(&f, &e1.sha, "1111111", &e1.image);
        f.enqueue_ok("cid9 running img9 ref9 worker\n");
        f.enqueue_ok("");
        let mut sink = |_l: &str| {};
        let o = rollback(&f, &spec(), &mut sink).unwrap();
        // truncated tail dropped; entries = [e1, e2] ⇒ bounce target still e1
        assert_eq!(o.sha, e1.sha);
        let e: HistoryEntry =
            serde_json::from_str(printf_payload(f.cmds().last().unwrap())).unwrap();
        assert_eq!(e.action, "rollback");
    }

    #[test]
    fn machine_tail_guard_rejects_corrupted_tail() {
        let mk = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        assert_eq!(
            parse_machine_tail(&mk(&[
                "hi",
                &format!("SHA={SHA}"),
                "SHORT=0123456",
                "IMAGE=x"
            ])),
            Some((SHA.into(), "0123456".into(), "x".into()))
        );
        assert!(parse_machine_tail(&mk(&["SHORT=0123456", "IMAGE=x"])).is_none()); // too short
        assert!(parse_machine_tail(&mk(&["SHORT=0123456", "IMAGE=x", "extra"])).is_none()); // late line
        let e = machine_tail_guard(
            &mk(&["SHA=aaa", "IMAGE=x", "late noise"]),
            "aaa",
            "bbb",
            "x",
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 1);
        assert!(e.to_string().contains("machine-line tail"));
    }

    #[test]
    fn git_host_and_repo_name_derivation() {
        assert_eq!(git_host("git@github.com:A/b.git"), "github.com");
        assert_eq!(
            git_host("https://gitlab.example.com/a/b"),
            "gitlab.example.com"
        );
        assert_eq!(git_host("ssh://git@host.example:2222/a/b"), "host.example");
        assert_eq!(git_host("not-a-url"), "github.com");
        assert_eq!(
            repo_name("git@github.com:Ajohnson-1/discord-bot.git"),
            "discord-bot"
        );
        assert_eq!(repo_name("https://x/y/z"), "z");
        assert_eq!(repo_name("weird*name.git"), "weird-name");
        assert_eq!(repo_name(""), "repo");
    }

    #[test]
    fn parse_history_skips_garbage_and_keeps_valid_lines() {
        let good = "{\"ts\":\"t\",\"sha\":\"abc\",\"short\":\"abc\",\"image\":\"i\",\"actor\":\"a\",\"action\":\"deploy\"}";
        let entries = parse_history(&format!("not json\n{good}\n{{oops\n\n{good}"));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].sha, "abc");
    }
}
