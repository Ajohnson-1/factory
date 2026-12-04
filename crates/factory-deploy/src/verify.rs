// Factory VERIFY stage (Rust port of scripts/verify-deploy.js at 4c75b7bc:).
//
// Six gates against the deployed host, services discovered from the host's own
// compose file (`config --services` — honors "and speck/glorb if defined"), all
// remote compose calls carrying `--env-file .deploy-env` (the one-line BOT_IMAGE
// source the deploy driver wrote):
//
//   services-discovery     — `compose config --services`; empty/error output is
//     a CONFIG error (exit 2, zero further remote calls), not a deploy FAIL.
//   health-running-s1/s2   — per service `compose ps -q` → `docker inspect
//     --format '{{json .}}'`; pass ⇔ State.Status == "running" AND RestartCount
//     0 (version-agnostic parse: docker v28 REMOVED State.RestartCount, pre-v25
//     lacks the top-level field — chain top-level → State → 0 with a detail
//     note). Sampled TWICE with the pause hook between (60s in production; no
//     remote `sleep` holding an ssh session), so a restart between samples
//     surfaces with BOTH entries in the s2 detail. Sample 1's per-service
//     StartedAt anchors the two boot-line scans below ("0001-01-01T00:00:00Z"
//     Go zero value ⇒ None ⇒ `--since 2m` fallback).
//   memory-boot-consistency — bot logs (`AI: memory ready … dim=<n>` / disabled
//     / unavailable) vs the STRICT config intent: enabled ⇔ env
//     AI_MEMORY_ENABLED == "true" (via `compose exec -T printenv`; exit 1 =
//     unset = NORMAL) || file aiMemoryEnabled === true as a STRICT JSON boolean
//     — a string "true" silently disables memory at boot, so a non-boolean file
//     value with no env override FAILS loudly here. Expected dim ⇔
//     Number(env MEMORY_EMBEDDING_DIMENSION ?? file memoryEmbeddingDimension ??
//     1024) || 1024, asserted against the `dim=` field of the ready line.
//   ai-hosts-probe         — a node probe delivered on SSH STDIN to
//     `compose exec -T bot node -` (the image has no curl; node global fetch),
//     run budget 60s, per-fetch AbortSignal 30s (cold embedder load observed
//     ~13s). The endpoint config is the SHARED hostCfg: the parsed
//     /app/config/config.json the memory gate read (`exec -T bot cat`, the
//     bind-mounted prod truth — the live compose layout sets NO AI-host env
//     vars, first live verify 2026-12-03; sushiHost is read by PROBE_SRC
//     itself inside the container, no harness discovery). An unreadable/
//     unparseable config SKIPS the probe with the named
//     "host config unreadable" detail, zero probe calls. The embeddings
//     target is composed host-side as (memoryEmbeddingHost || vmlxHost)
//     verbatim + '/embeddings' (embedder.js hostUrl() parity — never a port
//     guess) and baked into the payload's first line
//     `const EMBED_TARGET = <json>;` (JSON.stringify parity: falsy config ⇒
//     `null`, and the probe names the missing config itself) — the old
//     stdin mechanism, mirrored. The probe GETs <sushiHost>/v1/models on
//     sushiHost's own port — never a 12345 guess (the omlx endpoint moved
//     off the lmstudio-era port; the guess ECONNREFUSED the 2026-12-04
//     verify) — and POSTs the embeddings endpoint, each carrying the
//     config's API key as a bearer token when set (omlx 401s keyless
//     calls; unset keeps the historical keyless shape). Data must be a
//     non-empty array; printing
//     MODELS=/EMBED_DIM=; EMBED_DIM must equal the memory gate's expected dim —
//     2560 means the sushi chat endpoint is answering /v1/embeddings (the
//     embedder.js misroute note). INFRA RETRY (card 6aeab42bc4759702f8df2835):
//     HTTP 429/500/502/503/504 on either endpoint or a connect-level failure
//     prints `RETRYABLE=1 HTTP=.. CODE=.. RETRY_AFTER=..` and exits 75
//     (EX_TEMPFAIL) — TRANSIENT, so the gate re-probes IN PLACE up to 3x on
//     the 30/60/120s ladder through the pause hook before recording FAIL (the
//     last raw marker rides in the detail). Dim mismatch, empty models, and
//     other config defects stay fail-fast on a single attempt.
//   gateway-ready          — `Ready!` in each service's logs SINCE the
//     container's own StartedAt from health sample 1 (boot lines are one-time
//     writes — a fixed 2m window false-FAILs verify runs >2min post-startup;
//     `--since 2m` is the fallback when StartedAt is unknown). Any miss gets
//     exactly ONE recheck after one pause-hook call (cold-start grace); scan 2
//     is authoritative, retried service names ride in the detail.
//   logs-classifier        — the SHIPPED copy $DIR/deploy-host-logs.sh (the
//     deploy driver cp's it from the deployed sha's tree, so it can never go
//     stale; invoked with `bash`, its shebang interpreter — the script is
//     bash-only). exit 0 + VERDICT=clean → PASS; exit 2 +
//     VERDICT=memory-degraded → PASS (degraded-but-running is a legitimate
//     steady state; memory-boot-consistency owns the intent verdict); exit 1 →
//     FAIL (crash signatures); exit 3/4 → FAIL (the gate itself broke);
//     unparseable stdout → FAIL.
//
// Output contract: stdout is ONLY the verdict JSON (the scheduler pipes it
// straight into the comment stage); the human summary goes to stderr.
// Exit 0 on PASS; 1 on any failed check; 2 on the config-error path (unset
// host, or failed service discovery — same JSON shape + top-level "error").
//
// Driver==Self skips every compose-shaped gate: verification on the factory's
// own host is a single `systemctl --user is-active <unit>` probe standing in
// for the health gates; the remaining gates record pass=true
// detail="skipped: self driver".

use std::collections::HashMap;
use std::io::Write;

use serde::{Deserialize, Serialize};

use crate::config::{DeploySpec, Driver};
use crate::ssh::{Run, Runner};

/// Per-command ssh timeout for every verify call (the transport's default;
/// the ai-hosts-probe run carries its own PROBE_TIMEOUT_MS budget).
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Production pause between the two health samples (local sleep — never an
/// ssh `sleep` holding a session). The pause seam is duration-taking, so
/// this value applies to the sample gap only; the probe ladder and the
/// gateway grace sleep their own (finding 15 restored the old contract).
pub const SAMPLE_GAP_MS: u64 = 60_000;
/// systemd user unit backing the factory daemon on its own host (self
/// driver). SHARED with `selfdrv` (which arms and idempotence-probes the
/// same unit) — M5 review round-1 finding 3: verify used to probe
/// `factory` (= `factory.service`) while selfdrv armed
/// `factory-daemon.service`; two test suites pinned the two spellings and
/// CI could not see the split. One constant, one name.
pub const SELF_UNIT: &str = crate::selfdrv::UNIT;
/// Gateway cold-start grace before the recheck scan (the deleted Node
/// verify slept a dedicated 20s; restored verbatim now that the pause
/// seam carries durations — finding 15).
pub const GATEWAY_RECHECK_GRACE_SECS: u64 = 20;
/// systemd user unit name → service-ish label used in check details.
const GATEWAY_MARK_OK: &str = "✓";
const GATEWAY_MARK_BAD: &str = "✗";
/// The one-line BOT_IMAGE env file the deploy driver wrote (never logged).
const ENV_FILE: &str = ".deploy-env";
/// Fallback boot-line window when the container StartedAt is unknown.
const SINCE_FALLBACK: &str = "2m";
/// One ai-hosts-probe run's budget (the old `ssh.run(cmd, {timeoutMs:
/// 60000})` — embeddings may be slow on the Mac host; each fetch INSIDE the
/// probe carries a stricter 30s AbortSignal, verbatim in PROBE_SRC).
pub const PROBE_TIMEOUT_MS: u64 = 60_000;
/// Infra backoff schedule for the probe retry loop (card
/// 6aeab42bc4759702f8df2835): 3 retries matching the embeddings gateway's own
/// `retry_after 30`; max +210s on verify's already-slow path. The pause hook
/// is called once between attempts.
pub const PROBE_RETRY_LADDER_MS: [u64; 3] = [30_000, 60_000, 120_000];
/// The node probe executed INSIDE the bot container via `node -` on the ssh
/// stdin payload (CommonJS: stdin scripts are CJS regardless of package.json
/// type). Quoted from 4c75b7bc:scripts/verify-deploy.js:80-157 (template-
/// literal content between the backticks) with two omlx adaptations
/// (2026-12-04): the models GET uses sushiHost's own port (no 12345
/// guess) and both fetches carry the config's API key as a bearer token
/// when set (omlx 401s keyless calls). Reads the bind-mounted host config
/// for sushiHost/memoryEmbeddingModel and the key fields; the embeddings endpoint
/// arrives baked-in as EMBED_TARGET by the sole injection adaptation allowed:
/// the old verify prepended `const EMBED_TARGET = ${JSON.stringify(...)};` to
/// this exact source and shipped both as the stdin payload — mirrored here.
const PROBE_SRC: &str = r##"'use strict';
const fs = require('fs');
const RETRY_STATUSES = [429, 500, 502, 503, 504];
const NET_CODES = ['ECONNREFUSED', 'ECONNRESET', 'EHOSTDOWN', 'EHOSTUNREACH', 'ENOTFOUND', 'ETIMEDOUT'];
function marker(http, code, retryAfter) {
  return 'RETRYABLE=1 HTTP=' + http + ' CODE=' + code + ' RETRY_AFTER=' + retryAfter;
}
// Best-effort code/retry_after pull from an error body; observed shape:
// {"error":{"code":"model_load_failed","message":"Session is already running","retry_after":30}}
function bodyInfra(text) {
  try {
    const b = JSON.parse(text);
    const src = b && typeof b.error === 'object' && b.error ? b.error : b;
    const code = src && typeof src.code === 'string' ? src.code : '-';
    const ra = src && src.retry_after;
    const retry = typeof ra === 'number' && isFinite(ra) ? String(ra) : typeof ra === 'string' && ra !== '' ? ra : '-';
    return { code: code, retry: retry };
  } catch (e) {
    return { code: '-', retry: '-' };
  }
}
// Network-level fetch failure? Node fetch wraps syscalls as a TypeError whose
// cause carries the errno (ECONNREFUSED …); AbortSignal.timeout throws a
// TimeoutError DOMException. Anything else (JSON parse etc.) returns null =
// fail fast, today's behavior.
function netCode(e) {
  const cause = (e && e.cause) || {};
  const code = cause.code || (e && e.code) || '';
  if (NET_CODES.indexOf(code) !== -1) return code;
  const msg = String(cause.message || (e && e.message) || e);
  for (const n of NET_CODES) { if (msg.indexOf(n) !== -1) return n; }
  const name = (e && e.name) || '';
  return name === 'TimeoutError' || name === 'AbortError' ? 'TIMEOUT' : null;
}
// Non-OK response: retryable statuses emit the marker + exit 75; other statuses
// keep the historical stderr line (+ code/body when the body carried one).
async function nonOk(label, r) {
  let text = '';
  try { text = await r.text(); } catch (e) {}
  const b = bodyInfra(text);
  if (RETRY_STATUSES.indexOf(r.status) !== -1) {
    console.log(marker(String(r.status), b.code, b.retry));
    process.exit(75);
  }
  console.error('probe: ' + label + ' -> HTTP ' + r.status + (b.code !== '-' ? ' code=' + b.code : '') + (text ? ' body=' + text.slice(0, 120) : ''));
}

// Keyed endpoints (the omlx server 401s keyless calls on every route):
// attach the config's key as a bearer token when present; unset/empty
// keeps the historical keyless shape for auth-ignoring servers. The
// embed key follows the EMBED_TARGET host composition —
// memoryEmbeddingApiKey for memoryEmbeddingHost, vmlxApiKey for the
// vmlxHost fallback.
function bearer(key) {
  return typeof key === 'string' && key ? { authorization: 'Bearer ' + key } : {};
}
(async () => {
  const cfg = JSON.parse(fs.readFileSync('/app/config/config.json', 'utf8'));
  if (!cfg.sushiHost) { console.error('probe: config missing sushiHost'); process.exit(1); }
  if (!cfg.memoryEmbeddingModel) { console.error('probe: config missing memoryEmbeddingModel'); process.exit(1); }
  if (!EMBED_TARGET) { console.error('probe: no embedding host configured (memoryEmbeddingHost/vmlxHost)'); process.exit(1); }
  const models = new URL(cfg.sushiHost); models.pathname = '/v1/models';
  const embed = EMBED_TARGET;
  try {
    const r1 = await fetch(models, { signal: AbortSignal.timeout(30000), headers: bearer(cfg.sushiApiKey) });
    if (!r1.ok) { await nonOk('GET ' + models, r1); process.exit(1); }
    const j1 = await r1.json();
    if (!Array.isArray(j1.data) || j1.data.length === 0) { console.error('probe: models list empty'); process.exit(1); }
    console.log('MODELS=' + j1.data.length);
    const r2 = await fetch(embed, {
      method: 'POST',
      headers: Object.assign({ 'content-type': 'application/json' }, bearer(cfg.memoryEmbeddingApiKey || cfg.vmlxApiKey)),
      body: JSON.stringify({ model: cfg.memoryEmbeddingModel, input: 'factory-verify-probe' }),
      signal: AbortSignal.timeout(30000),
    });
    if (!r2.ok) { await nonOk('POST ' + embed, r2); process.exit(1); }
    const j2 = await r2.json();
    const v = j2.data && j2.data[0] && j2.data[0].embedding;
    if (!Array.isArray(v)) { console.error('probe: embeddings response carries no vector'); process.exit(1); }
    console.log('EMBED_DIM=' + v.length);
    process.exit(0);
  } catch (e) {
    const nc = netCode(e);
    if (nc) { console.log(marker('-', nc, '-')); process.exit(75); }
    console.error('probe: ' + (e && e.message ? e.message : String(e)));
    process.exit(1);
  }
})();
"##;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub pass: bool,
    pub detail: String,
}

/// The verdict object the scheduler consumes: stdout carries ONLY this JSON
/// (exact keys: verdict, checks, error); the human summary goes to stderr.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyVerdict {
    /// "PASS" | "FAIL" — never any other string.
    pub verdict: String,
    pub checks: Vec<Check>,
    /// Some(_) only on the config-error path (exit 2); None on PASS/FAIL.
    pub error: Option<String>,
}

impl VerifyVerdict {
    /// Print the pretty verdict JSON to stdout — the machine contract; the
    /// scheduler pipes this straight into the comment stage. Keys are exactly
    /// the struct fields (serde-verified by test).
    pub fn to_json_stdout(&self) {
        let json = serde_json::to_string_pretty(self).unwrap_or_else(|e| {
            format!("{{\"verdict\":\"FAIL\",\"checks\":[],\"error\":\"verdict serialization failed: {e}\"}}")
        });
        let stdout = std::io::stdout();
        let _ = writeln!(stdout.lock(), "{json}");
        let _ = stdout.lock().flush();
    }

    /// Human summary to stderr: one line per check + the closing VERDICT line.
    pub fn print_summary_stderr(&self) {
        let stderr = std::io::stderr();
        let mut lock = stderr.lock();
        for c in &self.checks {
            let status = if c.pass { "pass" } else { "fail" };
            let _ = writeln!(lock, "{}: {status} — {}", c.name, c.detail);
        }
        if let Some(err) = &self.error {
            let _ = writeln!(lock, "error: {err}");
        }
        let _ = writeln!(lock, "VERDICT {}", self.verdict);
        let _ = lock.flush();
    }

    /// 0 = PASS, 1 = any failed check, 2 = config error (same JSON shape,
    /// top-level "error" set — mirrors the old exit-code contract).
    pub fn exit_code(&self) -> i32 {
        if self.error.is_some() {
            2
        } else if self.verdict == "PASS" {
            0
        } else {
            1
        }
    }

    /// The tag the downstream comment grammar keys on.
    pub fn verdict_tag(&self) -> &'static str {
        if self.verdict == "PASS" {
            "[VERIFY:PASS]"
        } else {
            "[VERIFY:FAIL]"
        }
    }
}

/// Production entry: two health samples 60s apart plus the cold-start
/// grace, sleeping in-process for EXACTLY the requested duration — the
/// sample gap (`SAMPLE_GAP_MS`), the probe's 30/60/120s infra ladder, and
/// the 20s gateway grace each sleep their own value (finding 15: the old
/// duration-free hook flattened every wait to 60s).
pub fn verify_deploy(runner: &dyn Runner, spec: &DeploySpec) -> VerifyVerdict {
    verify_deploy_with_pause(runner, spec, &|d| std::thread::sleep(d))
}

/// The six gates with an injectable pause seam so unit tests drive the
/// sample gap, the probe retry ladder, and the gateway recheck without
/// waiting. Every call of `pause` is one production sleep — for the
/// DURATION the caller is owed (sample gap, ladder step, gateway grace).
pub fn verify_deploy_with_pause(
    runner: &dyn Runner,
    spec: &DeploySpec,
    pause: &dyn Fn(std::time::Duration),
) -> VerifyVerdict {
    if matches!(spec.driver, Driver::SelfDriver) {
        return verify_self(runner, &spec.dir);
    }
    // Config-error guard: docker-ssh verify is meaningless without a host, and
    // the contract is ZERO remote calls on this path (the old script exited 2
    // before ever opening the ssh seam).
    // An empty-string host is as unusable as a missing one — treat both as
    // the config-error path.
    if spec.host.as_deref().unwrap_or("").is_empty() {
        return VerifyVerdict {
            verdict: "FAIL".into(),
            checks: Vec::new(),
            error: Some(
                "DEPLOY_HOST unset: the docker-ssh verify needs a target host (set DEPLOY_HOST)"
                    .into(),
            ),
        };
    };

    let dir = spec.dir.as_str();
    let mut checks: Vec<Check> = Vec::new();

    // ---- discovery ----------------------------------------------------------
    let disc = run(
        runner,
        &format!("cd {dir} && docker compose --env-file {ENV_FILE} config --services"),
    );
    let services: Vec<String> = if let Some(0) = disc.code {
        disc.stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect()
    } else {
        Vec::new()
    };
    if services.is_empty() {
        let detail = match disc.code {
            Some(code) => format!(
                "compose config --services failed (exit {code}): {}",
                clip(trim2(&disc.stderr, &disc.stdout), 300)
            ),
            None => format!(
                "compose config --services timed out/killed: {}",
                clip(&disc.stderr, 300)
            ),
        };
        // Discovery failure is a CONFIG error (exit 2), not a deploy FAIL: the
        // scheduler must not roll back because verify could not even enumerate
        // services. Same JSON shape + top-level error.
        checks.push(Check {
            name: "services-discovery".into(),
            pass: false,
            detail,
        });
        return VerifyVerdict {
            verdict: "FAIL".into(),
            checks,
            error: Some(
                "services-discovery: compose config --services returned no services".into(),
            ),
        };
    }

    checks.push(Check {
        name: "services-discovery".into(),
        pass: true,
        detail: format!("services: {}", services.join(", ")),
    });

    // ---- 1. health, two samples ----------------------------------------------
    let s1 = health_sample(runner, dir, &services);
    let started = s1.started_at.clone();
    checks.push(Check {
        name: "health-running-s1".into(),
        pass: s1.pass,
        detail: s1.detail.clone(),
    });

    pause(std::time::Duration::from_millis(SAMPLE_GAP_MS));

    let s2 = health_sample(runner, dir, &services);
    let mut s2_detail = s2.detail.clone();
    if s1.pass && !s2.pass {
        // A restart between samples: both entries ride in the s2 detail so the
        // rc 0→>0 (or running→exited) bounce is visible in one line.
        s2_detail.push_str(&format!(
            " — restart between samples: s1[{}] s2[{}]",
            s1.detail, s2.detail
        ));
    }
    checks.push(Check {
        name: "health-running-s2".into(),
        pass: s2.pass,
        detail: s2_detail,
    });

    // ---- 2. memory boot vs strict config intent --------------------------------
    let (pass, detail, expected_dim, host_cfg) = memory_gate(runner, dir, &started);
    checks.push(Check {
        name: "memory-boot-consistency".into(),
        pass,
        detail,
    });

    // ---- 3. in-container AI hosts probe (ssh stdin payload) ---------------------
    // (gate numbering follows the deleted verify-deploy.js order: discovery,
    // health s1/s2, memory-boot-consistency, ai-hosts-probe, gateway-ready,
    // logs-classifier.) The gate consumes the SAME parsed config.json the
    // memory gate read — the old verify's shared `hostCfg` — for the
    // embeddings target. Transient infra retries IN PLACE on the pause hook;
    // config defects run exactly once.
    let (probe_pass, probe_detail) =
        probe_gate(runner, dir, expected_dim, host_cfg.as_ref(), pause);
    checks.push(Check {
        name: "ai-hosts-probe".into(),
        pass: probe_pass,
        detail: probe_detail,
    });

    // ---- 4. gateway ready, per service -----------------------------------------
    // Single recheck: Ready! can land just after the first scan (cold start);
    // one pause-hook call, rescan ALL services once — scan 2 is authoritative.
    let (marks, mut gw_ok) = scan_gateway(runner, dir, &services, &started);
    let retried: Vec<String> = marks
        .iter()
        .filter(|m| !m.ends_with(GATEWAY_MARK_OK))
        .map(|m| m.split(' ').next().unwrap_or("?").to_string())
        .collect();
    let mut final_marks = marks;
    if !retried.is_empty() {
        pause(std::time::Duration::from_secs(GATEWAY_RECHECK_GRACE_SECS));
        let (marks2, ok2) = scan_gateway(runner, dir, &services, &started);
        final_marks = marks2;
        gw_ok = ok2;
    }
    let mut gw_detail = final_marks.join(" ");
    if !retried.is_empty() {
        gw_detail.push_str(&format!(
            " (recheck after grace pause: {})",
            retried.join(", ")
        ));
    }
    checks.push(Check {
        name: "gateway-ready".into(),
        pass: gw_ok,
        detail: gw_detail,
    });

    // ---- 5. shipped log classifier, per service ---------------------------------
    let (cl_pass, cl_detail) = classifier_gate(runner, dir, &services);
    checks.push(Check {
        name: "logs-classifier".into(),
        pass: cl_pass,
        detail: cl_detail,
    });

    let verdict = if checks.iter().all(|c| c.pass) {
        "PASS"
    } else {
        "FAIL"
    };
    VerifyVerdict {
        verdict: verdict.into(),
        checks,
        error: None,
    }
}

/// Self-driver verify: no compose surface on the factory's own host — the
/// daemon is a systemd user unit, so the health story is
/// `systemctl --user is-active <unit>` PLUS a restart-landed proof, and the
/// compose-shaped gates record an explicit skip so the check list stays
/// uniform for downstream consumers.
///
/// The restart-landed gate is why a bare `is-active` could never verify a
/// self deploy (M5 review round-1 finding 4): `self_deploy` arms the
/// restart with a 2s delay, so a probe inside the window reads the OLD
/// daemon active and PASSes the pre-deploy binary — the untruthful state
/// C2 forbids. The proof is a timestamp comparison: the unit's
/// `ActiveEnterTimestamp` must be at or after the last `.deploy-history`
/// entry's `ts` (the same record `self_deploy` appends, so deploy→verify
/// carries the bound through the append-only ledger, not a process
/// variable). No history ⇒ no bound ⇒ FAIL: an unbounded active unit is
/// exactly the lie being guarded against.
fn verify_self(runner: &dyn Runner, dir: &str) -> VerifyVerdict {
    let probe = run(runner, &format!("systemctl --user is-active {SELF_UNIT}"));
    let (pass, detail) = match probe.code {
        Some(0) if probe.stdout.trim() == "active" => {
            (true, format!("systemd user unit {SELF_UNIT}: active"))
        }
        Some(0) => (
            false,
            format!(
                "systemd user unit {SELF_UNIT}: unexpected is-active output '{}'",
                clip(probe.stdout.trim(), 200)
            ),
        ),
        Some(code) => (
            false,
            format!(
                "systemd user unit {SELF_UNIT}: is-active exit {code}: {}",
                clip(
                    if probe.stdout.trim().is_empty() {
                        probe.stderr.trim()
                    } else {
                        probe.stdout.trim()
                    },
                    200
                )
            ),
        ),
        None => (
            false,
            format!(
                "systemd user unit {SELF_UNIT}: probe timed out/killed: {}",
                clip(probe.stderr.trim(), 200)
            ),
        ),
    };
    // Restart-landed proof (finding 4). cat is tolerant of a missing file
    // (2>/dev/null: an absent history reads as an empty one).
    let hist = run(runner, &format!("cat {dir}/.deploy-history 2>/dev/null"));
    let floor = crate::driver::parse_history(&hist.stdout)
        .last()
        .map(|e| e.ts.clone());
    let (land_pass, land_detail) = match floor {
        None => (
            false,
            format!("no .deploy-history entry under {dir} — a bare is-active would credit the pre-deploy daemon; nothing to bound the restart against"),
        ),
        Some(ts) => {
            let shown = run(
                runner,
                &format!("TZ=UTC0 systemctl --user show {SELF_UNIT} -p ActiveEnterTimestamp"),
            );
            match (parse_systemd_ts(&shown.stdout), parse_deploy_ts(&ts)) {
                (Some(entered), Some(deployed)) if entered >= deployed => (
                    true,
                    format!(
                        "unit entered active at {} >= last deploy ts {} — the restart landed",
                        entered.to_rfc3339(),
                        ts
                    ),
                ),
                (Some(entered), Some(deployed)) => (
                    false,
                    format!(
                        "unit active since {} predates the last deploy ({}) — the OLD daemon is still running; the armed restart did not land",
                        entered.to_rfc3339(),
                        deployed.to_rfc3339(),
                    )
                ),
                (None, _) => (
                    false,
                    format!(
                        "ActiveEnterTimestamp unreadable from `systemctl show` output '{}' — expected UTC (TZ=UTC0 was requested) or a numeric offset; a bare zone abbreviation fails closed rather than skewing the bound",
                        clip(shown.stdout.trim(), 120)
                    ),
                ),
                (_, None) => (
                    false,
                    format!("deploy-history ts {ts:?} is not an ISO-8601 UTC timestamp"),
                ),
            }
        }
    };
    let skipped = |name: &str| Check {
        name: name.into(),
        pass: true,
        detail: "skipped: self driver".into(),
    };
    let mut checks = vec![skipped("services-discovery")];
    checks.push(Check {
        name: "health-running-s1".into(),
        pass,
        detail,
    });
    checks.push(Check {
        name: "restart-landed".into(),
        pass: land_pass,
        detail: land_detail,
    });
    checks.push(skipped("health-running-s2"));
    checks.push(skipped("memory-boot-consistency"));
    checks.push(skipped("ai-hosts-probe"));
    checks.push(skipped("gateway-ready"));
    checks.push(skipped("logs-classifier"));
    VerifyVerdict {
        verdict: if checks.iter().all(|c| c.pass) {
            "PASS"
        } else {
            "FAIL"
        }
        .into(),
        checks,
        error: None,
    }
}

/// `systemctl show -p ActiveEnterTimestamp` prints
/// `Fri 2026-12-03 04:44:40 UTC` (empty or `n/a` for a unit that never
/// started) — and on a NON-UTC host it prints that host's zone: systemd's
/// formatter does not reliably honor `TZ`, so the probe asks for UTC
/// (`TZ=UTC0`, round-2 minor: assuming the UTC token silently re-based a
/// `CEST` stamp by hours, shifting the restart-landed floor) but the
/// parser does NOT assume the answer. It accepts a numeric offset tail
/// (`+0100` / `+01:00` via `%z`) or a literal `UTC`, and REFUSES anything
/// else: an unresolvable zone abbreviation fails closed (None ⇒ check
/// FAILS loudly) instead of silently skewing the bound.
fn parse_systemd_ts(out: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let body = out
        .lines()
        .find_map(|l| l.strip_prefix("ActiveEnterTimestamp="))?
        .trim();
    let (_, rest) = body.split_once(' ')?; // drop the weekday token
    if let Ok(dt) = chrono::DateTime::parse_from_str(rest, "%Y-%m-%d %H:%M:%S %z") {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    let naive = rest.strip_suffix(" UTC")?;
    chrono::NaiveDateTime::parse_from_str(naive.trim(), "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|n| chrono::TimeZone::from_utc_datetime(&chrono::Utc, &n))
}

/// The `.deploy-history` ts (RFC3339 UTC milliseconds, `now_ts`'s format).
fn parse_deploy_ts(ts: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|d| d.with_timezone(&chrono::Utc))
}

/// One gate runner call with the uniform per-command timeout and no stdin.
fn run(runner: &dyn Runner, cmd: &str) -> Run {
    runner.run(cmd, None, DEFAULT_TIMEOUT_MS)
}

/// Per-service health read: `compose ps -q` → `docker inspect --format
/// '{{json .}}'`. Mirrors the old healthSample(): an ssh/transport error, a
/// failed compose/docker call, or unparseable inspect JSON ABORTS the sample
/// as a failed check (partial StartedAt map still rides along), the rest
/// aggregates per-service `{svc}={status}/{rc}` parts.
struct Sample {
    pass: bool,
    detail: String,
    /// svc → container StartedAt (ISO) or None (absent/zero/unknown) — sample
    /// 1's map anchors the two boot-line scans.
    started_at: HashMap<String, Option<String>>,
}

fn health_sample(runner: &dyn Runner, dir: &str, services: &[String]) -> Sample {
    let mut parts: Vec<String> = Vec::new();
    let mut missing_rc: Vec<String> = Vec::new();
    let mut started_at: HashMap<String, Option<String>> = HashMap::new();
    let abort = |detail: String, started_at: HashMap<String, Option<String>>| Sample {
        pass: false,
        detail,
        started_at,
    };
    for svc in services {
        let ps = run(
            runner,
            &format!("cd {dir} && docker compose --env-file {ENV_FILE} ps -q {svc}"),
        );
        let cid = match ps.code {
            None => {
                return abort(
                    format!("{svc}: ssh error: {}", clip(ps.stderr.trim(), 200)),
                    started_at,
                )
            }
            Some(0) => ps
                .stdout
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(|s| s.to_string()),
            Some(code) => {
                return abort(
                    format!(
                        "{svc}: compose ps -q failed (exit {code}): {}",
                        clip(ps.stderr.trim(), 200)
                    ),
                    started_at,
                )
            }
        };
        let Some(cid) = cid else {
            // Container absent: same FAIL path as stopped, with a null start
            // anchor (boot-line scans fall back to --since 2m).
            parts.push(format!("{svc}=absent/-"));
            started_at.insert(svc.clone(), None);
            continue;
        };
        let ins = run(
            runner,
            &format!("docker inspect --format '{{{{json .}}}}' {cid}"),
        );
        let doc = match ins.code {
            None => {
                return abort(
                    format!("{svc}: ssh error: {}", clip(ins.stderr.trim(), 200)),
                    started_at,
                )
            }
            Some(0) => ins.stdout,
            Some(code) => {
                return abort(
                    format!(
                        "{svc}: docker inspect failed (exit {code}): {}",
                        clip(ins.stderr.trim(), 200)
                    ),
                    started_at,
                )
            }
        };
        let parsed = match parse_inspect(&doc) {
            Ok(p) => p,
            Err(e) => {
                return abort(
                    format!(
                        "{svc}: inspect output is not JSON: {}{}",
                        clip(doc.trim(), 120),
                        if e.is_empty() {
                            String::new()
                        } else {
                            format!(" ({e})")
                        },
                    ),
                    started_at,
                )
            }
        };
        if parsed.rc_missing {
            missing_rc.push(svc.clone());
        }
        started_at.insert(svc.clone(), parsed.started_at);
        let mut part = format!("{svc}={}/{}", parsed.status, parsed.rc);
        if parsed.status != "running" {
            part.push_str(&format!(
                " exit={}{}",
                parsed.exit_code,
                if parsed.oom { ",oom" } else { "" }
            ));
        }
        parts.push(part);
    }
    let mut detail = parts.join(" ");
    if !missing_rc.is_empty() {
        detail.push_str(&format!(
            " — RestartCount absent for: {} (treated 0)",
            missing_rc.join(", ")
        ));
    }
    let pass = parts.iter().all(|p| p.contains("=running/0"));
    Sample {
        pass,
        detail,
        started_at,
    }
}

/// One parse path for `docker inspect --format '{{json .}}'` docs.
/// Version-agnostic RestartCount chain: v28 REMOVED .State.RestartCount;
/// pre-v25 has no top-level field — top-level (v25+) → State (pre-v25) → 0 +
/// missing flag. The Contract gate condition is State.Status == "running".
struct Parsed {
    status: String,
    rc: i64,
    rc_missing: bool,
    started_at: Option<String>,
    exit_code: String,
    oom: bool,
}

fn parse_inspect(text: &str) -> Result<Parsed, String> {
    let doc: serde_json::Value = serde_json::from_str(text.trim()).map_err(|e| e.to_string())?;
    let state = doc.get("State").cloned().unwrap_or(serde_json::Value::Null);
    let status = state
        .get("Status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let (rc, rc_missing) = match doc
        .get("RestartCount")
        .and_then(|v| v.as_i64())
        .or_else(|| state.get("RestartCount").and_then(|v| v.as_i64()))
    {
        Some(rc) => (rc, false),
        None => (0, true),
    };
    // Boot-line scan window anchor: Ready!/memory lines are one-time boot
    // writes, so log fetches start at the container's own start, not a fixed
    // 2m. "0001-01-01T00:00:00Z" = Go zero value (never started) → None.
    let started_at = state
        .get("StartedAt")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty() && !s.starts_with("0001-01-01"))
        .map(String::from);
    let exit_code = state
        .get("ExitCode")
        .and_then(|v| v.as_i64())
        .map(|c| c.to_string())
        .unwrap_or_else(|| "unknown".into());
    let oom = state
        .get("OOMKilled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Ok(Parsed {
        status,
        rc,
        rc_missing,
        started_at,
        exit_code,
        oom,
    })
}

/// `--since` anchor for one service's boot-line scan: container StartedAt from
/// health sample 1, else the fixed 2m fallback.
fn log_since(svc: &str, started: &HashMap<String, Option<String>>) -> String {
    started
        .get(svc)
        .and_then(|s| s.clone())
        .unwrap_or_else(|| SINCE_FALLBACK.into())
}

/// Last line containing `marker` (boot lines are re-emitted on restart — the
/// most recent occurrence is the current truth).
fn last_line_with(text: &str, marker: &str) -> Option<String> {
    text.lines()
        .rev()
        .find(|l| l.contains(marker))
        .map(|l| l.to_string())
}

/// In-container env var via `compose exec -T <svc> printenv <VAR>`. printenv
/// exits 1 for an unset variable — that is the NORMAL answer, not an error.
/// Empty value or transport hiccup = unset (the runtime treats '' the same:
/// !== 'true'; NaN/0 dimension falls through to the file value).
fn env_var(runner: &dyn Runner, dir: &str, svc: &str, name: &str) -> Option<String> {
    let r = run(
        runner,
        &format!("cd {dir} && docker compose --env-file {ENV_FILE} exec -T {svc} printenv {name}"),
    );
    if r.code != Some(0) {
        return None;
    }
    let v = r.stdout.trim();
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}

/// JS `Number(x) || 1024` semantics on JSON values: numbers pass through
/// (bool/null coerce as JS does), numeric strings parse, anything else is NaN
/// → the fallback. NaN/±∞/0 → 1024.
fn js_number(value: &serde_json::Value) -> f64 {
    match value {
        serde_json::Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        serde_json::Value::Bool(true) => 1.0,
        serde_json::Value::Bool(false) | serde_json::Value::Null => 0.0,
        serde_json::Value::String(s) => s.trim().parse::<f64>().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

/// Display a JS number the way the old detail strings did (integral values
/// print without the decimal point).
fn fmt_num(x: f64) -> String {
    if x.is_finite() && x == x.trunc() && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}

/// `dim=<digits>` extraction from a memory-ready boot line.
fn extract_dim(line: &str) -> Option<f64> {
    let idx = line.find("dim=")? + 4;
    let digits: String = line[idx..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

/// Gate 2: boot lines vs STRICT config intent. Returns (pass, detail,
/// expected_dim, host_cfg); dim is Some and host_cfg the parsed document
/// once the config was read and parsed — the ai-hosts-probe gate consumes
/// both exactly the way the old verify shared `hostCfg`, and both stay None
/// when this gate aborted before any intent could be derived.
fn memory_gate(
    runner: &dyn Runner,
    dir: &str,
    started: &HashMap<String, Option<String>>,
) -> (bool, String, Option<f64>, Option<serde_json::Value>) {
    let logs = run(
        runner,
        &format!(
            "cd {dir} && docker compose --env-file {ENV_FILE} logs bot --since {}",
            log_since("bot", started)
        ),
    );
    let cfg = run(
        runner,
        &format!("cd {dir} && docker compose --env-file {ENV_FILE} exec -T bot cat /app/config/config.json"),
    );
    if logs.code.is_none() || cfg.code.is_none() {
        return (
            false,
            format!(
                "ssh error: {}",
                clip(trim2(logs.stderr.trim(), cfg.stderr.trim()), 300)
            ),
            None,
            None,
        );
    }
    if cfg.code != Some(0) {
        return (
            false,
            format!(
                "read /app/config/config.json failed (exit {}): {}",
                unwrap_code(cfg.code),
                clip(cfg.stderr.trim(), 200)
            ),
            None,
            None,
        );
    }
    let host_cfg: serde_json::Value = match serde_json::from_str(cfg.stdout.trim()) {
        Ok(v) => v,
        Err(_) => {
            return (
                false,
                format!(
                    "config.json is not parseable JSON: {}",
                    clip(cfg.stdout.trim(), 120)
                ),
                None,
                None,
            )
        }
    };
    // Runtime intent precedence, mirrored literally:
    //   enabled ⇔ env AI_MEMORY_ENABLED === 'true' || file aiMemoryEnabled ===
    //             true (STRICT JSON boolean — a string "true" silently disables)
    //   dim     ⇔ Number(env MEMORY_EMBEDDING_DIMENSION ?? file
    //             memoryEmbeddingDimension ?? 1024) || 1024
    let env_mem = env_var(runner, dir, "bot", "AI_MEMORY_ENABLED");
    let env_dim_raw = env_var(runner, dir, "bot", "MEMORY_EMBEDDING_DIMENSION");
    let env_enabled = env_mem.as_deref() == Some("true");
    let env_dim: Option<f64> = env_dim_raw
        .as_deref()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|n| n.is_finite());
    let file_dim = host_cfg
        .get("memoryEmbeddingDimension")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let expected_dim = {
        let raw = match (env_dim, file_dim.is_null()) {
            (Some(n), _) => n,
            (None, false) => js_number(&file_dim),
            (None, true) => 1024.0,
        };
        if raw.is_finite() && raw != 0.0 {
            raw
        } else {
            1024.0
        }
    };

    let raw = host_cfg.get("aiMemoryEnabled");
    if !env_enabled && raw.map(|v| !v.is_boolean()).unwrap_or(false) {
        // The silent-disable footgun (config.js strict === true): string "true"
        // DISABLES memory at boot yet reads as enabled — never let it pass.
        let raw_json = serde_json::to_string(raw.unwrap()).unwrap_or_else(|_| "?".into());
        let env_json = match &env_mem {
            Some(v) => format!("\"{v}\""),
            None => "null".into(),
        };
        return (
            false,
            format!(
                "aiMemoryEnabled={raw_json} is not a JSON boolean — the runtime treats only strict true as enabled (a string value silently disables memory; env AI_MEMORY_ENABLED={env_json} is not 'true')"
            ),
            Some(expected_dim),
            Some(host_cfg.clone()),
        );
    }
    let intent = env_enabled
        || raw
            .map(|v| v.is_boolean() && v.as_bool() == Some(true))
            .unwrap_or(false);
    let ready = last_line_with(&logs.stdout, "AI: memory ready");
    let disabled = last_line_with(&logs.stdout, "AI: memory disabled");
    let unavailable = last_line_with(&logs.stdout, "AI: memory unavailable");
    let (pass, detail) = if intent {
        if let Some(ready) = ready {
            match extract_dim(&ready) {
                None => (
                    false,
                    format!(
                        "intent=enabled ready line carries no dim= field: {}",
                        clip(ready.trim(), 200)
                    ),
                ),
                Some(dim) if dim != expected_dim => (
                    false,
                    format!(
                        "intent=enabled observed=ready dim={} expected={} — dimension mismatch",
                        fmt_num(dim),
                        fmt_num(expected_dim)
                    ),
                ),
                Some(dim) => {
                    let env_note =
                        if env_enabled && raw.map(|v| v.as_bool() != Some(true)).unwrap_or(true) {
                            " (env AI_MEMORY_ENABLED=true)"
                        } else {
                            ""
                        };
                    (
                        true,
                        format!(
                            "intent=enabled{env_note} observed=ready dim={}",
                            fmt_num(dim)
                        ),
                    )
                }
            }
        } else if let Some(disabled) = disabled {
            (
                false,
                format!(
                    "intent=enabled but observed disabled line — inconsistency: {}",
                    clip(disabled.trim(), 200)
                ),
            )
        } else if let Some(unavailable) = unavailable {
            (
                false,
                format!(
                    "intent=enabled but booted degraded: {}",
                    clip(unavailable.trim(), 200)
                ),
            )
        } else {
            (
                false,
                "no memory boot line in the scanned log window".into(),
            )
        }
    } else if disabled.is_some() {
        (true, "intent=disabled observed=disabled".into())
    } else if let Some(ready) = ready {
        (
            false,
            format!(
                "intent=disabled but observed ready line — inconsistency: {}",
                clip(ready.trim(), 200)
            ),
        )
    } else {
        (
            false,
            "no memory boot line in the scanned log window".into(),
        )
    };
    (pass, detail, Some(expected_dim), Some(host_cfg))
}

/// embedder.js hostUrl() parity (the old verify-deploy.js:163-168
/// embedEndpoint): raw (memoryEmbeddingHost || vmlxHost) verbatim, trailing
/// slashes stripped, '/embeddings' appended. Never a port/path guess.
fn embed_endpoint(raw: &str) -> String {
    format!("{}/embeddings", raw.trim_end_matches('/'))
}

/// Node `cfg.memoryEmbeddingHost || cfg.vmlxHost` (verify-deploy.js:164):
/// JS || truthiness — absent, null, false, "" and 0 fall through; any other
/// value is the raw host (numbers/true stringify, as JS would coerce them).
/// None = both falsy = embedEndpoint's `null` (EMBED_TARGET = null).
fn embed_raw_from_cfg(cfg: &serde_json::Value) -> Option<String> {
    ["memoryEmbeddingHost", "vmlxHost"]
        .iter()
        .filter_map(|key| cfg.get(*key))
        .find_map(|v| match v {
            serde_json::Value::Null | serde_json::Value::Bool(false) => None,
            serde_json::Value::String(s) if s.is_empty() => None,
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) if n.as_f64() == Some(0.0) => None,
            other => Some(other.to_string()),
        })
}

/// A probe run classified as TRANSIENT infra: RETRYABLE=1 marker on probe
/// STDOUT (robust through the ssh seam — stderr/exit-code can be laundered by
/// the transport) and/or exit 75 EX_TEMPFAIL (belt). Rides the retry ladder.
#[derive(Clone)]
struct Infra {
    http: String,
    code: String,
    line: String,
}

/// The old classifyInfraRetry contract: a code=None transport death means the
/// probe never spoke — today's error status, never retried here; the marker
/// regex or a bare exit 75 makes the run retryable.
fn classify_infra_retry(probe: &Run) -> Option<Infra> {
    probe.code?;
    if let Some(infra) = parse_retry_marker(&probe.stdout) {
        return Some(infra);
    }
    (probe.code == Some(75)).then(|| Infra {
        http: "-".into(),
        code: "exit75".into(),
        line: "RETRYABLE=1 (no marker line; exit 75)".into(),
    })
}

/// `RETRYABLE=1 HTTP=(\S+) CODE=(\S+) RETRY_AFTER=(\S+)` — the probe's own
/// machine marker, hand-rolled to the same strictness (labeled fields, single
/// separators, non-empty tokens). Returns the reconstructed full marker as
/// the raw line for the exhaustion detail.
fn parse_retry_marker(stdout: &str) -> Option<Infra> {
    let idx = stdout.find("RETRYABLE=1 HTTP=")?;
    let rest = &stdout[idx + "RETRYABLE=1 HTTP=".len()..];
    let (http, rest) = marker_token(rest)?;
    let rest = rest.strip_prefix(" CODE=")?;
    let (code, rest) = marker_token(rest)?;
    let rest = rest.strip_prefix(" RETRY_AFTER=")?;
    let (retry, _) = marker_token(rest)?;
    Some(Infra {
        http: http.to_string(),
        code: code.to_string(),
        line: format!("RETRYABLE=1 HTTP={http} CODE={code} RETRY_AFTER={retry}"),
    })
}

/// One `(\S+)` marker field, plus the remainder to keep parsing from.
fn marker_token(s: &str) -> Option<(&str, &str)> {
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    Some((&s[..end], &s[end..]))
}

/// Human-parseable infra label for the recovered-after-retry narrative
/// (the old infraLabel).
fn infra_label(infra: &Infra) -> String {
    if infra.http != "-" {
        if infra.code != "-" {
            format!("HTTP {} {}", infra.http, infra.code)
        } else {
            format!("HTTP {}", infra.http)
        }
    } else {
        format!("NET {}", infra.code)
    }
}

/// The probe's stdout contract fields: first `<KEY><digits>` occurrence
/// (MODELS=… / EMBED_DIM=…), mirroring the old /MODELS=(\d+)/ search.
fn probe_field(stdout: &str, key: &str) -> Option<f64> {
    let mut from = 0;
    while let Some(rel) = stdout[from..].find(key) {
        let start = from + rel + key.len();
        let digits: String = stdout[start..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if !digits.is_empty() {
            return digits.parse().ok();
        }
        from = start;
    }
    None
}

/// Final classification of a probe run that ended WITHOUT the retryable
/// marker (budget exhaustion is handled by the caller). Detail strings mirror
/// the old probeOutcome byte-for-byte.
fn probe_outcome(
    probe: &Run,
    expected_dim: f64,
    retries: usize,
    last_infra: Option<&Infra>,
) -> (bool, String) {
    if probe.code.is_none() {
        return (false, format!("ssh error: {}", clip(&probe.stderr, 300)));
    }
    if probe.code != Some(0) {
        return (
            false,
            format!(
                "probe exit {}: {}",
                unwrap_code(probe.code),
                clip(probe.stderr.trim(), 300)
            ),
        );
    }
    let (models, embed_dim) = match (
        probe_field(&probe.stdout, "MODELS="),
        probe_field(&probe.stdout, "EMBED_DIM="),
    ) {
        (Some(m), Some(d)) => (m, d),
        // exit 0 but the contract fields are absent/garbage — never a panic.
        _ => {
            return (
                false,
                format!(
                    "probe output unparseable: {}",
                    clip(probe.stdout.trim(), 200)
                ),
            )
        }
    };
    if embed_dim != expected_dim {
        // A 2560 is the sushi CHAT endpoint answering /v1/embeddings (the
        // embedder.js DIM_FAILURE_NOTE misroute) — a CONFIG defect, retried
        // nothing.
        let note = if embed_dim == 2560.0 {
            format!("sushi misroute: embed host returned {embed_dim}-dim chat vectors")
        } else {
            "embedding dimension mismatch".into()
        };
        return (
            false,
            format!(
                "MODELS={} EMBED_DIM={} expected={} — {note}",
                fmt_num(models),
                fmt_num(embed_dim),
                fmt_num(expected_dim)
            ),
        );
    }
    let base = format!(
        "MODELS={} EMBED_DIM={} (expected {})",
        fmt_num(models),
        fmt_num(embed_dim),
        fmt_num(expected_dim)
    );
    let detail = if retries == 0 {
        base
    } else {
        format!(
            "{base} — recovered after retry {retries} of {} (infra: {})",
            PROBE_RETRY_LADDER_MS.len(),
            last_infra
                .map(infra_label)
                .unwrap_or_else(|| "infra".into())
        )
    };
    (true, detail)
}

/// Gate 3: the in-container AI hosts probe. Discovery is the SHARED
/// hostCfg — the parsed /app/config/config.json the memory gate already
/// read (the old verify-deploy.js:345→425 `hostCfg` chain), because that
/// bind-mounted file is prod truth: the live compose layout (first live
/// verify, 2026-12-03) sets NO AI-host env vars in the bot container, so
/// env-based discovery could never pass a real deploy. The embeddings raw
/// host is memoryEmbeddingHost || vmlxHost under JS truthiness; absent ⇒
/// EMBED_TARGET = null is baked and the probe names the missing config
/// itself (exit 1), exactly like the original. sushiHost needs no harness
/// discovery at all — PROBE_SRC reads config.json inside the container.
/// expected_dim None = the memory gate never got a readable config — same
/// skip the old verify recorded as `skipped: host config unreadable`.
/// The stdin payload mirrors the old injection exactly:
/// `const EMBED_TARGET = <JSON string>;` + a newline + PROBE_SRC verbatim.
/// Transient infra (RETRYABLE=1 marker or exit 75) re-probes IN PLACE on the
/// 30/60/120s ladder through the pause hook; FAIL only once the budget is
/// spent (card 6aeab42bc4759702f8df2835 — the rollback-storm fix). Config
/// defects (dim mismatch, empty models, unparseable output, ssh transport
/// death) stay fail-fast on the single attempt, as today.
fn probe_gate(
    runner: &dyn Runner,
    dir: &str,
    expected_dim: Option<f64>,
    host_cfg: Option<&serde_json::Value>,
    pause: &dyn Fn(std::time::Duration),
) -> (bool, String) {
    let Some(expected_dim) = expected_dim else {
        return (
            false,
            "skipped: host config unreadable (see memory-boot-consistency) — probe skipped, zero probe calls".into(),
        );
    };
    let embed_target = host_cfg
        .and_then(embed_raw_from_cfg)
        .map(|raw| embed_endpoint(&raw));
    // The old payload, mirrored: `const probeInput =
    // \`const EMBED_TARGET = ${JSON.stringify(embedTarget)};\n${PROBE_SRC}\``
    // — the target arrives baked-in as a const line so the probe mirrors
    // embedder.js hostUrl() EXACTLY without guessing; None stringifies to
    // `null` (JSON.stringify(null) parity).
    let target_lit = serde_json::to_string(&embed_target).unwrap_or_else(|_| "null".to_string());
    let payload = format!("const EMBED_TARGET = {target_lit};\n{PROBE_SRC}");
    let cmd = format!("cd {dir} && docker compose --env-file {ENV_FILE} exec -T bot node -");
    let mut probe = runner.run(&cmd, Some(&payload), PROBE_TIMEOUT_MS);
    let mut infra = classify_infra_retry(&probe);
    let mut last_infra = infra.clone();
    let mut retries = 0usize;
    while infra.is_some() && retries < PROBE_RETRY_LADDER_MS.len() {
        pause(std::time::Duration::from_millis(
            PROBE_RETRY_LADDER_MS[retries],
        ));
        retries += 1;
        probe = runner.run(&cmd, Some(&payload), PROBE_TIMEOUT_MS);
        infra = classify_infra_retry(&probe);
        if infra.is_some() {
            last_infra = infra.clone();
        }
    }
    if let Some(exhausted) = infra {
        return (
            false,
            format!(
                "infra retries exhausted ({}s): {}",
                PROBE_RETRY_LADDER_MS
                    .iter()
                    .map(|ms| (ms / 1000).to_string())
                    .collect::<Vec<_>>()
                    .join("/"),
                exhausted.line
            ),
        );
    }
    probe_outcome(&probe, expected_dim, retries, last_infra.as_ref())
}

/// Gate 4 scan pass: per service `logs <svc> --since <anchor>`, `Ready!`
/// presence. Returns the per-service marks + all-ok.
fn scan_gateway(
    runner: &dyn Runner,
    dir: &str,
    services: &[String],
    started: &HashMap<String, Option<String>>,
) -> (Vec<String>, bool) {
    let mut marks = Vec::with_capacity(services.len());
    let mut ok = true;
    for svc in services {
        let r = run(
            runner,
            &format!(
                "cd {dir} && docker compose --env-file {ENV_FILE} logs {svc} --since {}",
                log_since(svc, started)
            ),
        );
        if r.code.is_none() {
            ok = false;
            marks.push(format!("{svc} ssh-error"));
        } else {
            let hit = r.stdout.contains("Ready!");
            if !hit {
                ok = false;
            }
            marks.push(format!(
                "{svc} {}",
                if hit {
                    GATEWAY_MARK_OK
                } else {
                    GATEWAY_MARK_BAD
                }
            ));
        }
    }
    (marks, ok)
}

/// The classifier's single contract line: `^VERDICT=(\S+) count=(\d+)$`.
fn parse_verdict_line(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let line = line.trim_end();
        let Some(rest) = line.strip_prefix("VERDICT=") else {
            continue;
        };
        let Some(sp) = rest.find(" count=") else {
            continue;
        };
        let verdict = &rest[..sp];
        let count = &rest[sp + " count=".len()..];
        if !verdict.is_empty()
            && !verdict.contains(char::is_whitespace)
            && !count.is_empty()
            && count.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(line.to_string());
        }
    }
    None
}

/// Gate 5: the SHIPPED copy `bash $DIR/deploy-host-logs.sh <svc> --since 2m`.
/// Exit-code contract: 0 clean / 2 memory-degraded = PASS; 1 crash = FAIL;
/// 3/4 the gate itself broke = FAIL; anything else (including a VERDICT line
/// that disagrees with the exit code) = FAIL.
fn classifier_gate(runner: &dyn Runner, dir: &str, services: &[String]) -> (bool, String) {
    let mut parts = Vec::with_capacity(services.len());
    let mut ok = true;
    for svc in services {
        let r = run(
            runner,
            &format!("cd {dir} && bash deploy-host-logs.sh {svc} --since 2m"),
        );
        let vm = parse_verdict_line(&r.stdout);
        match (r.code, vm.as_deref()) {
            (None, _) => {
                ok = false;
                parts.push(format!("{svc}: ssh-error"));
            }
            (Some(0), Some(v)) if v.starts_with("VERDICT=clean count=") => {
                parts.push(format!("{svc}: {v} (exit 0)"));
            }
            (Some(2), Some(v)) if v.starts_with("VERDICT=memory-degraded count=") => {
                // degraded-but-running is the legitimate steady state of a
                // memory-disabled host; memory-boot-consistency owns the
                // config-intent verdict.
                parts.push(format!("{svc}: {v} (exit 2)"));
            }
            (Some(1), v) => {
                ok = false;
                parts.push(format!(
                    "{svc}: {} (exit 1 — crash signatures)",
                    v.unwrap_or("VERDICT unparseable")
                ));
            }
            (Some(code @ 3 | code @ 4), _) => {
                ok = false;
                parts.push(format!(
                    "{svc}: exit {code} — classifier gate itself failed: {}",
                    clip(r.stderr.trim(), 120)
                ));
            }
            (Some(code), v) => {
                ok = false;
                parts.push(format!(
                    "{svc}: exit {code} with unparseable stdout: {}",
                    match v {
                        Some(v) => format!("{v} (verdict disagrees with exit {code})"),
                        None => clip(r.stdout.trim(), 120).to_string(),
                    }
                ));
            }
        }
    }
    (ok, parts.join("; "))
}

fn trim2<'a>(primary: &'a str, fallback: &'a str) -> &'a str {
    if primary.is_empty() {
        fallback
    } else {
        primary
    }
}

fn unwrap_code(code: Option<i32>) -> i32 {
    code.unwrap_or(-1)
}

fn clip(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DeploySpec;
    use serde_json::Value;
    use std::cell::RefCell;

    /// One scripted command reply: (exit code, stdout, stderr).
    type Reply = (Option<i32>, String, String);
    /// One scripted fake entry: (command needle, replies for repeat calls).
    type ScriptEntry = (String, Vec<Reply>);

    /// Scripted in-process fake: the MOST RECENTLY registered needle whose
    /// substring matches the command answers (so tests override the happy
    /// baseline by registering later); a multi-reply script pops and repeats
    /// its last entry (the old DI seam). Unscripted commands FAIL as a
    /// transport error so a missing script entry never masquerades as success.
    struct FakeRunner {
        script: RefCell<Vec<ScriptEntry>>,
        calls: RefCell<Vec<String>>,
        /// stdin payloads delivered, in call order (the probe is the only
        /// stdin-carrying gate — its verbatim source is contract).
        stdins: RefCell<Vec<Option<String>>>,
    }

    impl FakeRunner {
        fn new() -> Self {
            FakeRunner {
                script: RefCell::new(Vec::new()),
                calls: RefCell::new(Vec::new()),
                stdins: RefCell::new(Vec::new()),
            }
        }
        fn on(&self, needle: &str, replies: Vec<Reply>) -> &Self {
            assert!(!replies.is_empty(), "empty script entry for {needle:?}");
            self.script.borrow_mut().push((needle.to_string(), replies));
            self
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
        fn call_count_containing(&self, needle: &str) -> usize {
            self.calls
                .borrow()
                .iter()
                .filter(|c| c.contains(needle))
                .count()
        }
        /// The stdin of the FIRST recorded call whose command contains
        /// `needle` (the probe payload assertion seam).
        fn stdin_for(&self, needle: &str) -> Option<String> {
            let calls = self.calls.borrow();
            let stdins = self.stdins.borrow();
            calls
                .iter()
                .zip(stdins.iter())
                .find(|(cmd, _)| cmd.contains(needle))
                .and_then(|(_, s)| s.clone())
        }
    }

    impl Runner for FakeRunner {
        fn run(&self, cmd: &str, stdin: Option<&str>, _timeout_ms: u64) -> Run {
            self.calls.borrow_mut().push(cmd.to_string());
            self.stdins.borrow_mut().push(stdin.map(String::from));
            for (needle, replies) in self.script.borrow_mut().iter_mut().rev() {
                if cmd.contains(needle.as_str()) {
                    let (code, stdout, stderr) = if replies.len() > 1 {
                        replies.remove(0)
                    } else {
                        replies[0].clone()
                    };
                    return Run {
                        code,
                        stdout,
                        stderr,
                    };
                }
            }
            Run {
                code: None,
                stdout: String::new(),
                stderr: format!("UNSCRIPTED command reached the fake transport: {cmd}"),
            }
        }
    }

    fn ok_line(stdout: &str) -> Reply {
        (Some(0), stdout.into(), String::new())
    }
    fn exit(code: i32, stdout: &str, stderr: &str) -> Reply {
        (Some(code), stdout.into(), stderr.into())
    }

    /// Build an inspect JSON doc: `rc_top` = the v25+ top-level field,
    /// `rc_state` = the pre-v25 `.State.RestartCount` — None omits each field
    /// (both None models the docker v28 shape where neither carries it).
    fn inspect_doc(
        status: &str,
        rc_top: Option<i64>,
        rc_state: Option<i64>,
        started_at: &str,
    ) -> String {
        let mut state = serde_json::Map::new();
        state.insert("Status".into(), Value::String(status.into()));
        state.insert("StartedAt".into(), Value::String(started_at.into()));
        if let Some(rc) = rc_state {
            state.insert("RestartCount".into(), Value::from(rc));
        }
        let mut doc = serde_json::Map::new();
        doc.insert("State".into(), Value::Object(state));
        if let Some(rc) = rc_top {
            doc.insert("RestartCount".into(), Value::from(rc));
        }
        serde_json::Value::Object(doc).to_string()
    }

    const STARTED: &str = "2026-12-01T10:00:00Z";
    const GO_ZERO: &str = "0001-01-01T00:00:00Z";

    fn spec_docker() -> DeploySpec {
        DeploySpec {
            driver: Driver::DockerSsh,
            host: Some("deploy.example".into()),
            user: "factory".into(),
            key_path: "/home/factory/.ssh/factory_deploy_ed25519".into(),
            dir: "/opt/discord-bot".into(),
            repo_url: "git@github.example:acme/discord-bot.git".into(),
            image_repo: "registry.example/acme/discord-bot".into(),
            base_branch: "master".into(),
            deploy_actor: Some("ci".into()),
        }
    }

    fn spec_self() -> DeploySpec {
        DeploySpec {
            driver: Driver::SelfDriver,
            ..spec_docker()
        }
    }

    /// Happy one-service host: bot running from STARTED, memory enabled with
    /// dim=1024 observed, Ready! in logs, classifier clean.
    fn happy_runner() -> FakeRunner {
        let f = FakeRunner::new();
        f.on("config --services", vec![ok_line("bot\n")]);
        f.on("ps -q bot", vec![ok_line("cid1\n")]);
        f.on(
            "inspect --format '{{json .}}' cid1",
            vec![ok_line(&inspect_doc("running", Some(0), None, STARTED))],
        );
        f.on(
            "logs bot --since",
            vec![ok_line(
                "2026-12-01T10:00:05Z bot | AI: memory ready dim=1024\nReady!\n",
            )],
        );
        f.on(
            "exec -T bot cat",
            vec![ok_line(
                "{\"aiMemoryEnabled\":true,\"sushiHost\":\"http://192.168.0.145:12345/v1\",\"memoryEmbeddingHost\":\"http://192.168.0.145:8080/v1\"}"
            )],
        );
        // printenv exit 1 for both env vars = unset = the NORMAL answer.
        f.on("printenv AI_MEMORY_ENABLED", vec![exit(1, "", "")]);
        f.on("printenv MEMORY_EMBEDDING_DIMENSION", vec![exit(1, "", "")]);
        // ai-hosts-probe: endpoints come from the config.json above (prod
        // layout — no AI-host env in the bot container); probe prints its
        // contract lines.
        f.on(
            "exec -T bot node -",
            vec![ok_line("MODELS=3\nEMBED_DIM=1024\n")],
        );
        f.on(
            "deploy-host-logs.sh",
            vec![ok_line("VERDICT=clean count=0\n")],
        );
        f
    }

    fn noop(_d: std::time::Duration) {}

    fn find<'a>(v: &'a VerifyVerdict, name: &str) -> &'a Check {
        v.checks.iter().find(|c| c.name == name).expect(name)
    }

    #[test]
    fn pass_all_gates() {
        let f = happy_runner();
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert_eq!(v.verdict, "PASS");
        assert_eq!(v.verdict_tag(), "[VERIFY:PASS]");
        assert_eq!(v.exit_code(), 0);
        assert!(v.error.is_none());
        let names: Vec<&str> = v.checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "services-discovery",
                "health-running-s1",
                "health-running-s2",
                "memory-boot-consistency",
                "ai-hosts-probe",
                "gateway-ready",
                "logs-classifier"
            ]
        );
        assert!(v.checks.iter().all(|c| c.pass));
        // services-discovery passes silently (old JS never recorded it on the
        // happy path); here it rides along as a passing check — verdict logic
        // is unchanged (all-pass ⇔ PASS).
        assert_eq!(find(&v, "services-discovery").detail, "services: bot");
        assert!(find(&v, "memory-boot-consistency")
            .detail
            .contains("observed=ready dim=1024"));
        assert_eq!(f.call_count_containing("ps -q bot"), 2); // two samples
    }

    #[test]
    fn v28_top_level_restart_count_parsed() {
        let f = happy_runner();
        // v28: RestartCount ONLY top-level (State.RestartCount removed).
        f.on(
            "inspect --format '{{json .}}' cid1",
            vec![ok_line(&inspect_doc("running", Some(3), None, STARTED))],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert_eq!(v.verdict, "FAIL");
        assert_eq!(v.verdict_tag(), "[VERIFY:FAIL]");
        assert_eq!(v.exit_code(), 1);
        let s1 = find(&v, "health-running-s1");
        assert!(!s1.pass);
        assert!(s1.detail.contains("bot=running/3"), "{}", s1.detail);
        assert!(!s1.detail.contains("RestartCount absent"), "{}", s1.detail);
    }

    #[test]
    fn pre_v25_state_restart_count_parsed() {
        let f = happy_runner();
        // pre-v25: RestartCount ONLY under State.
        f.on(
            "inspect --format '{{json .}}' cid1",
            vec![ok_line(&inspect_doc("running", None, Some(2), STARTED))],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert!(!find(&v, "health-running-s1").pass);
        assert!(find(&v, "health-running-s1")
            .detail
            .contains("bot=running/2"));
    }

    #[test]
    fn missing_restart_count_treated_zero_with_note() {
        let f = happy_runner();
        // Neither generation's field present → chain falls to 0 + detail note.
        f.on(
            "inspect --format '{{json .}}' cid1",
            vec![ok_line(&inspect_doc("running", None, None, STARTED))],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        let s1 = find(&v, "health-running-s1");
        assert!(s1.pass, "{}", s1.detail);
        assert!(
            s1.detail
                .contains("RestartCount absent for: bot (treated 0)"),
            "{}",
            s1.detail
        );
        assert_eq!(v.verdict, "PASS");
    }

    #[test]
    fn restart_between_samples_fails_with_both_entries() {
        let f = happy_runner();
        // sample 1: rc 0; sample 2: restarted once → rc 1 (the deterministic
        // bounce a crash-loop shows between the two samples).
        f.on(
            "inspect --format '{{json .}}' cid1",
            vec![
                ok_line(&inspect_doc("running", Some(0), None, STARTED)),
                ok_line(&inspect_doc("running", Some(1), None, STARTED)),
            ],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        let s2 = find(&v, "health-running-s2");
        assert!(!s2.pass);
        assert!(
            s2.detail
                .contains("restart between samples: s1[bot=running/0] s2[bot=running/1]"),
            "{}",
            s2.detail
        );
        assert_eq!(v.verdict, "FAIL");
        assert_eq!(v.exit_code(), 1);
    }

    #[test]
    fn boot_scans_scoped_to_started_at_with_2m_fallback() {
        let f = happy_runner();
        // Two services: bot has a real StartedAt, speck reports the Go zero
        // value → its boot-line scans MUST fall back to --since 2m.
        f.on("config --services", vec![ok_line("bot\nspeck\n")]);
        f.on("ps -q speck", vec![ok_line("cid2\n")]);
        f.on(
            "inspect --format '{{json .}}' cid2",
            vec![ok_line(&inspect_doc("running", Some(0), None, GO_ZERO))],
        );
        f.on(
            "logs speck --since",
            vec![ok_line("bot-ish worker Ready!\n")],
        );
        f.on(
            "deploy-host-logs.sh speck",
            vec![ok_line("VERDICT=clean count=0\n")],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert_eq!(v.verdict, "PASS", "{:?}", v.checks);
        let calls = f.calls();
        // memory + gateway scans for bot anchor on the container's own start.
        assert!(
            calls.iter().any(
                |c| c.contains("logs bot --since") && c.contains(&format!("--since {STARTED}"))
            ),
            "{calls:?}"
        );
        // speck: zero-value StartedAt → fallback window.
        assert!(
            calls.iter().any(|c| c.contains("logs speck --since 2m")),
            "{calls:?}"
        );
    }

    #[test]
    fn gateway_single_recheck_after_pause_counts() {
        let f = happy_runner();
        // Scan order into the shared "logs bot --since" script: memory scan
        // (no Ready! needed for the memory intent path), gateway scan 1 misses
        // Ready!, gateway scan 2 has it. Scan 2 is authoritative and exactly
        // ONE recheck runs — proven by the pause-hook count: 1 sample gap + 1
        // cold-start grace = 2. A second recheck would show 3.
        f.on(
            "logs bot --since",
            vec![
                ok_line("AI: memory ready dim=1024\n"),         // memory scan
                ok_line("booting...\n"),                        // gateway scan 1: miss
                ok_line("AI: memory ready dim=1024\nReady!\n"), // gateway scan 2: hit
            ],
        );
        let pauses = RefCell::new(0usize);
        let v = verify_deploy_with_pause(&f, &spec_docker(), &|_| *pauses.borrow_mut() += 1);
        assert_eq!(*pauses.borrow(), 2, "pause hook calls");
        assert_eq!(
            f.call_count_containing("logs bot --since"),
            3,
            "{:?}",
            f.calls()
        );
        let gw = find(&v, "gateway-ready");
        assert!(gw.pass, "{}", gw.detail);
        assert!(gw.detail.contains("bot ✓"), "{}", gw.detail);
        assert!(
            gw.detail.contains("(recheck after grace pause: bot)"),
            "{}",
            gw.detail
        );
        assert_eq!(v.verdict, "PASS");
    }

    #[test]
    fn gateway_recheck_still_missing_fails() {
        let f = happy_runner();
        f.on(
            "logs bot --since",
            vec![
                ok_line("AI: memory ready dim=1024\n"),
                ok_line("booting...\n"),       // scan 1 miss
                ok_line("still booting...\n"), // scan 2 miss — FAIL is final
            ],
        );
        let pauses = RefCell::new(0usize);
        let v = verify_deploy_with_pause(&f, &spec_docker(), &|_| *pauses.borrow_mut() += 1);
        assert_eq!(*pauses.borrow(), 2, "exactly ONE recheck");
        let gw = find(&v, "gateway-ready");
        assert!(!gw.pass);
        assert!(gw.detail.contains("bot ✗"));
        assert!(gw.detail.contains("recheck after grace pause: bot"));
        assert_eq!(v.verdict, "FAIL");
    }

    #[test]
    fn gateway_scoped_to_started_at_anchor() {
        let f = happy_runner();
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert_eq!(v.verdict, "PASS");
        // Boot-line scans anchor on the container's own StartedAt from sample
        // 1, never a bare fixed window when it is known.
        assert!(f
            .calls()
            .iter()
            .any(|c| c.contains(&format!("logs bot --since {STARTED}"))));
    }

    #[test]
    fn classifier_exit_code_matrix() {
        // (exit, stdout) → expected gate pass + detail fragment.
        let cases: Vec<(i32, &str, bool, &str)> = vec![
            (0, "VERDICT=clean count=0", true, "(exit 0)"),
            (2, "VERDICT=memory-degraded count=4", true, "(exit 2)"), // legitimate steady state
            (1, "VERDICT=crash count=2", false, "crash signatures"),
            (3, "", false, "classifier gate itself failed"),
            (4, "", false, "classifier gate itself failed"),
            (0, "VERDICT=crash count=1", false, "disagrees with exit 0"), // contract says exit 1 for crash
            (
                1,
                "chatter\nVERDICT=crash count=1",
                false,
                "VERDICT=crash count=1 (exit 1",
            ), // marker rides amid chatter
            (1, "unparseable noise", false, "VERDICT unparseable"),
            (
                7,
                "VERDICT=clean count=0",
                false,
                "exit 7 with unparseable stdout",
            ), // unexpected code
        ];
        for (code, stdout, expect_pass, frag) in cases {
            let f = happy_runner();
            f.on(
                "deploy-host-logs.sh",
                vec![exit(code, stdout, "stderr noise")],
            );
            let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
            let cl = find(&v, "logs-classifier");
            assert_eq!(
                cl.pass, expect_pass,
                "case ({code}, {stdout:?}) → {}",
                cl.detail
            );
            assert!(
                cl.detail.contains(frag),
                "case ({code}, {stdout:?}) → {}",
                cl.detail
            );
        }
    }

    #[test]
    fn truncated_json_inspect_fails_not_panic() {
        // Garbage / truncated inspect JSON aborts the sample as a failed
        // check — never a panic.
        for junk in [
            "",
            "{\"State\":",
            "not json at all",
            "{\"State\":{\"Status\":\"run",
        ] {
            let f = happy_runner();
            f.on("inspect --format '{{json .}}' cid1", vec![ok_line(junk)]);
            let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
            let s1 = find(&v, "health-running-s1");
            assert!(!s1.pass, "junk {junk:?}");
            assert!(
                s1.detail.contains("inspect output is not JSON"),
                "junk {junk:?}: {}",
                s1.detail
            );
            assert_eq!(v.verdict, "FAIL");
        }
    }

    #[test]
    fn truncated_json_config_fails_not_panic() {
        for junk in ["", "{\"aiMemoryEnabled\":tr", "}{"] {
            let f = happy_runner();
            f.on("exec -T bot cat", vec![ok_line(junk)]);
            let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
            let mem = find(&v, "memory-boot-consistency");
            assert!(!mem.pass, "junk {junk:?}");
            assert!(
                mem.detail.contains("config.json is not parseable JSON"),
                "junk {junk:?}: {}",
                mem.detail
            );
        }
    }

    #[test]
    fn strict_boolean_intent_nonboolean_fails() {
        // The silent-disable footgun: STRING "true" disables memory at boot
        // yet reads as enabled to a loose parser — must FAIL loudly.
        for raw in ["\"true\"", "1", "null"] {
            let f = happy_runner();
            f.on(
                "exec -T bot cat",
                vec![ok_line(&format!("{{\"aiMemoryEnabled\":{raw}}}"))],
            );
            let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
            let mem = find(&v, "memory-boot-consistency");
            assert!(!mem.pass, "raw {raw:?}");
            assert!(
                mem.detail.contains("not a JSON boolean"),
                "raw {raw:?}: {}",
                mem.detail
            );
        }
        // env AI_MEMORY_ENABLED=true overrides the file → intent=enabled, pass.
        let f = happy_runner();
        f.on(
            "exec -T bot cat",
            vec![ok_line("{\"aiMemoryEnabled\":\"yes please\"}")],
        );
        f.on("printenv AI_MEMORY_ENABLED", vec![ok_line("true\n")]);
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        let mem = find(&v, "memory-boot-consistency");
        assert!(mem.pass, "{}", mem.detail);
        assert!(mem
            .detail
            .contains("intent=enabled (env AI_MEMORY_ENABLED=true) observed=ready dim=1024"));
    }

    #[test]
    fn dim_expectation_chain() {
        // file dim beats default: file=1536, boot dim=1024 → mismatch FAIL.
        let f = happy_runner();
        f.on(
            "exec -T bot cat",
            vec![ok_line(
                "{\"aiMemoryEnabled\":true,\"memoryEmbeddingDimension\":1536}",
            )],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert!(!find(&v, "memory-boot-consistency").pass);
        assert!(find(&v, "memory-boot-consistency")
            .detail
            .contains("expected=1536"));
        // env dim beats file dim: env=1536 matches boot dim → pass.
        let f = happy_runner();
        f.on(
            "exec -T bot cat",
            vec![ok_line(
                "{\"aiMemoryEnabled\":true,\"memoryEmbeddingDimension\":1024}",
            )],
        );
        f.on(
            "printenv MEMORY_EMBEDDING_DIMENSION",
            vec![ok_line("1536\n")],
        );
        f.on(
            "logs bot --since",
            vec![ok_line("AI: memory ready dim=1536\nReady!\n")],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert!(
            find(&v, "memory-boot-consistency").pass,
            "{}",
            find(&v, "memory-boot-consistency").detail
        );
        // Number() || 1024: env dim "0" → fallback 1024 → pass against dim=1024.
        let f = happy_runner();
        f.on("printenv MEMORY_EMBEDDING_DIMENSION", vec![ok_line("0\n")]);
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert!(find(&v, "memory-boot-consistency").pass);
        // intent=disabled ⇔ observed disabled line: pass.
        let f = happy_runner();
        f.on(
            "exec -T bot cat",
            vec![ok_line("{\"aiMemoryEnabled\":false}")],
        );
        f.on(
            "logs bot --since",
            vec![ok_line("AI: memory disabled\nReady!\n")],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert_eq!(
            find(&v, "memory-boot-consistency").detail,
            "intent=disabled observed=disabled"
        );
        assert_eq!(v.verdict, "PASS");
        // intent=disabled but a ready line → inconsistency FAIL.
        let f = happy_runner();
        f.on("exec -T bot cat", vec![ok_line("{}")]);
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert!(!find(&v, "memory-boot-consistency").pass);
        assert!(find(&v, "memory-boot-consistency")
            .detail
            .contains("intent=disabled but observed ready"));
    }

    /// A `.deploy-history` line with the given ts (the restart bound).
    fn hist_line(ts: &str) -> String {
        format!(
            "{{\"ts\":\"{ts}\",\"sha\":\"{}\",\"short\":\"0123456\",\"image\":\"daemon\",\"actor\":\"ci\",\"action\":\"deploy\"}}\n",
            "a".repeat(40)
        )
    }

    fn self_verify_runner(is_active: &str, history: &str, entered: &str) -> FakeRunner {
        let f = FakeRunner::new();
        f.on(
            "is-active factory-daemon.service",
            vec![ok_line(&format!("{is_active}\n"))],
        );
        f.on(
            "cat /opt/discord-bot/.deploy-history",
            vec![ok_line(history)],
        );
        f.on(
            "show factory-daemon.service -p ActiveEnterTimestamp",
            vec![ok_line(&format!("ActiveEnterTimestamp={entered}\n"))],
        );
        f
    }

    #[test]
    fn self_driver_skips_and_probes_unit() {
        // Deploy at 04:44:35, unit entered active at 04:44:40 ⇒ the armed
        // restart landed ⇒ PASS.
        let f = self_verify_runner(
            "active",
            hist_line("2026-12-03T04:44:35.553Z").trim(),
            "Fri 2026-12-03 04:44:40 UTC",
        );
        let v = verify_deploy_with_pause(&f, &spec_self(), &noop);
        assert_eq!(v.verdict, "PASS");
        assert_eq!(v.exit_code(), 0);
        assert_eq!(v.checks.len(), 8);
        assert!(find(&v, "health-running-s1").pass);
        assert!(find(&v, "health-running-s1").detail.contains("active"));
        assert!(
            find(&v, "restart-landed").pass,
            "{}",
            find(&v, "restart-landed").detail
        );
        for name in [
            "services-discovery",
            "health-running-s2",
            "memory-boot-consistency",
            "ai-hosts-probe",
            "gateway-ready",
            "logs-classifier",
        ] {
            let c = find(&v, name);
            assert!(
                c.pass && c.detail == "skipped: self driver",
                "{name}: {}",
                c.detail
            );
        }
        // No compose surface touched on the self driver.
        assert!(
            f.calls()
                .iter()
                .all(|c| !c.contains("docker") && !c.contains("compose")),
            "{:?}",
            f.calls()
        );
        assert_eq!(f.calls().len(), 3);

        // inactive unit → FAIL (verdict contract identical to docker path).
        let f = self_verify_runner(
            "inactive",
            hist_line("2026-12-03T04:44:35.553Z").trim(),
            "Fri 2026-12-03 04:44:40 UTC",
        );
        let v = verify_deploy_with_pause(&f, &spec_self(), &noop);
        assert_eq!(v.verdict, "FAIL");
        assert_eq!(v.verdict_tag(), "[VERIFY:FAIL]");
        assert_eq!(v.exit_code(), 1);
        assert!(!find(&v, "health-running-s1").pass);
    }

    #[test]
    fn self_verify_fails_when_the_restart_did_not_land() {
        // The 2s-arm window lie: unit ACTIVE but entered long before the
        // deploy ts ⇒ the pre-deploy daemon is still running ⇒ FAIL with
        // the old-daemon explanation (finding 4).
        let f = self_verify_runner(
            "active",
            hist_line("2026-12-03T04:44:35.553Z").trim(),
            "Fri 2026-12-03 03:00:00 UTC",
        );
        let v = verify_deploy_with_pause(&f, &spec_self(), &noop);
        assert_eq!(v.verdict, "FAIL");
        let c = find(&v, "restart-landed");
        assert!(!c.pass);
        assert!(c.detail.contains("OLD daemon"), "{}", c.detail);
        // health-running-s1 still says active — the proof is orthogonal.
        assert!(find(&v, "health-running-s1").pass);
    }

    #[test]
    fn self_verify_without_history_fails_closed() {
        // An empty history means nothing bounds the restart: an active
        // unit proves only that SOME daemon is running.
        let f = self_verify_runner("active", "", "Fri 2026-12-03 04:44:40 UTC");
        let v = verify_deploy_with_pause(&f, &spec_self(), &noop);
        assert_eq!(v.verdict, "FAIL");
        let c = find(&v, "restart-landed");
        assert!(!c.pass);
        assert!(c.detail.contains("nothing to bound"), "{}", c.detail);
        // With no floor there is no `show` call either: cat → decide.
        assert!(f
            .calls()
            .iter()
            .all(|c| !c.contains("ActiveEnterTimestamp")));
    }

    #[test]
    fn systemd_ts_parser_is_zone_proofed() {
        // Round-2 minor R2-2: the probe requests TZ=UTC0, but the parser
        // may not ASSUME the answer — a non-UTC host used to make
        // restart-landed fail every verify (or worse, before the fail
        // closed: read a CEST stamp as UTC and skew the bound by hours).
        use chrono::{TimeZone, Utc};
        let utc = parse_systemd_ts("ActiveEnterTimestamp=Fri 2026-12-03 04:44:40 UTC\n");
        assert_eq!(
            utc,
            Some(
                Utc.with_ymd_and_hms(2026, 12, 3, 4, 44, 40)
                    .single()
                    .expect("valid utc")
            )
        );
        // A numeric offset tail resolves to the true instant:
        // 05:44:40+0100 is the same moment as 04:44:40 UTC.
        let offset = parse_systemd_ts("ActiveEnterTimestamp=Fri 2026-12-03 05:44:40 +0100\n");
        assert_eq!(offset, utc, "offset tail resolves to the same instant");
        assert!(
            parse_systemd_ts("ActiveEnterTimestamp=Fri 2026-12-03 5:44:40 PM +01:00").is_none(),
            "a 12-hour clock is not systemd's format"
        );
        // An unresolvable zone ABBREVIATION fails closed — never a guess.
        assert!(
            parse_systemd_ts("ActiveEnterTimestamp=Fri 2026-12-03 05:44:40 CEST\n").is_none(),
            "a bare zone name must not be re-based as UTC"
        );
        // Never-started units and noise.
        assert!(parse_systemd_ts("ActiveEnterTimestamp=n/a\n").is_none());
        assert!(parse_systemd_ts("").is_none());
    }

    #[test]
    fn missing_host_is_config_error_with_zero_remote_calls() {
        let f = happy_runner();
        let spec = DeploySpec {
            host: None,
            ..spec_docker()
        };
        let v = verify_deploy_with_pause(&f, &spec, &noop);
        assert_eq!(v.verdict, "FAIL");
        assert_eq!(v.exit_code(), 2);
        assert!(v.error.is_some());
        assert!(v.checks.is_empty());
        assert!(
            f.calls().is_empty(),
            "config error must not touch the transport: {:?}",
            f.calls()
        );
    }

    #[test]
    fn discovery_failure_is_config_error_exit_2() {
        // compose config --services fails → services empty → exit 2 + top
        // level error, zero further calls (never a rollback-triggering FAIL).
        let f = FakeRunner::new();
        f.on(
            "config --services",
            vec![exit(1, "", "no such file: docker-compose.yml")],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert_eq!(v.verdict, "FAIL");
        assert_eq!(v.exit_code(), 2);
        assert!(v.error.is_some());
        assert_eq!(v.checks.len(), 1);
        assert_eq!(v.checks[0].name, "services-discovery");
        assert_eq!(
            f.calls().len(),
            1,
            "zero further calls after discovery: {:?}",
            f.calls()
        );

        // exit 0 but EMPTY service list is the same config error.
        let f = FakeRunner::new();
        f.on("config --services", vec![ok_line("\n")]);
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert_eq!(v.exit_code(), 2);
        assert_eq!(f.calls().len(), 1);
    }

    #[test]
    fn ssh_transport_failure_fails_sample_not_panic() {
        // code None = timed out/killed: sample 1 aborts as failed, the scan
        // gates mark ssh-error, nothing panics, verdict FAIL exit 1 (NOT the
        // config-error 2 — the transport failing is a deploy problem).
        let f = happy_runner();
        f.on(
            "ps -q bot",
            vec![(None, String::new(), "ssh: connect timeout".into())],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert!(!find(&v, "health-running-s1").pass);
        assert!(find(&v, "health-running-s1").detail.contains("ssh error"));
        assert_eq!(v.verdict, "FAIL");
        assert_eq!(v.exit_code(), 1);
    }

    #[test]
    fn json_verdict_exact_key_contract() {
        let f = happy_runner();
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        let value: serde_json::Value = serde_json::to_value(&v).unwrap();
        let keys: Vec<&str> = {
            let mut k: Vec<&str> = value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            k.sort_unstable();
            k
        };
        assert_eq!(keys, ["checks", "error", "verdict"], "verdict JSON keys");
        assert_eq!(value["verdict"], "PASS");
        assert!(value["error"].is_null());
        let first = &value["checks"][0];
        let mut ck: Vec<&str> = first
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        ck.sort_unstable();
        assert_eq!(ck, ["detail", "name", "pass"], "check JSON keys");
        // The whole object round-trips through serde_json — the scheduler
        // pipes stdout straight into the comment stage.
        let text = serde_json::to_string(&v).unwrap();
        let back: VerifyVerdict = serde_json::from_str(&text).unwrap();
        assert_eq!(back, v);
    }

    // ---- ai-hosts-probe (gate 3) ------------------------------------------------

    #[test]
    fn probe_success_passes_with_models_and_dim_detail() {
        // Happy probe: exit 0 + MODELS/EMBED_DIM lines matching the memory
        // gate's expected dim (1024) → pass, single run, no ladder pauses.
        let f = happy_runner();
        let pauses = RefCell::new(0usize);
        let v = verify_deploy_with_pause(&f, &spec_docker(), &|_| *pauses.borrow_mut() += 1);
        let p = find(&v, "ai-hosts-probe");
        assert!(p.pass, "{}", p.detail);
        assert_eq!(p.detail, "MODELS=3 EMBED_DIM=1024 (expected 1024)");
        assert_eq!(*pauses.borrow(), 1, "sample gap only — no infra retry");
        assert_eq!(f.call_count_containing("exec -T bot node -"), 1);
        assert_eq!(v.verdict, "PASS");
    }

    #[test]
    fn probe_stdin_carries_verbatim_source_and_baked_target() {
        // The old injection, mirrored: `const EMBED_TARGET = <json>;` +
        // newline + PROBE_SRC byte-for-byte, delivered on the probe call's
        // stdin. memoryEmbeddingHost beats vmlxHost (JS || truthiness),
        // trailing slashes stripped, '/embeddings' appended (hostUrl()
        // parity — no port guessing). Hosts come from the shared
        // config.json read, never from container env.
        let f = happy_runner();
        f.on(
            "exec -T bot cat",
            vec![ok_line(
                "{\"aiMemoryEnabled\":true,\"memoryEmbeddingHost\":\"http://embed.local:9999/custom/v1///\",\"vmlxHost\":\"http://vmlx.local/v1\"}"
            )],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert!(
            find(&v, "ai-hosts-probe").pass,
            "{}",
            find(&v, "ai-hosts-probe").detail
        );
        let stdin = f
            .stdin_for("exec -T bot node -")
            .expect("probe stdin payload");
        assert!(
            stdin.starts_with(
                "const EMBED_TARGET = \"http://embed.local:9999/custom/v1/embeddings\";\n"
            ),
            "{stdin}"
        );
        assert!(stdin.contains(PROBE_SRC), "probe source must be verbatim");
        assert!(
            stdin.contains("AbortSignal.timeout(30000)"),
            "the 30s per-fetch budget rides in the source"
        );
        // vmlxHost fallback: empty memoryEmbeddingHost is falsy (JS ||), so
        // vmlxHost rides verbatim.
        let f = happy_runner();
        f.on(
            "exec -T bot cat",
            vec![ok_line(
                "{\"aiMemoryEnabled\":true,\"memoryEmbeddingHost\":\"\",\"vmlxHost\":\"http://192.168.0.145:8080/v1\"}"
            )],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        assert!(
            find(&v, "ai-hosts-probe").pass,
            "{}",
            find(&v, "ai-hosts-probe").detail
        );
        let stdin = f
            .stdin_for("exec -T bot node -")
            .expect("probe stdin payload");
        assert!(
            stdin
                .starts_with("const EMBED_TARGET = \"http://192.168.0.145:8080/v1/embeddings\";\n"),
            "{stdin}"
        );
        assert!(stdin.contains(PROBE_SRC));
    }

    #[test]
    fn probe_retryable_recovers_on_first_retry() {
        // RETRYABLE=1 marker + exit 75 → ONE pause-hook call (30s rung),
        // second run clean → pass with the recovered-after-retry narrative.
        let f = happy_runner();
        f.on(
            "exec -T bot node -",
            vec![
                exit(
                    75,
                    "RETRYABLE=1 HTTP=503 CODE=model_load_failed RETRY_AFTER=30\n",
                    "probe noise",
                ),
                ok_line("MODELS=3\nEMBED_DIM=1024\n"),
            ],
        );
        let pauses = RefCell::new(0usize);
        let v = verify_deploy_with_pause(&f, &spec_docker(), &|_| *pauses.borrow_mut() += 1);
        let p = find(&v, "ai-hosts-probe");
        assert!(p.pass, "{}", p.detail);
        assert!(
            p.detail
                .contains("recovered after retry 1 of 3 (infra: HTTP 503 model_load_failed)"),
            "{}",
            p.detail
        );
        assert_eq!(*pauses.borrow(), 2, "sample gap + exactly one ladder pause");
        assert_eq!(f.call_count_containing("exec -T bot node -"), 2);
        assert_eq!(v.verdict, "PASS");
    }

    #[test]
    fn probe_infra_retries_exhaust_after_three_ladder_pauses() {
        // 4 consecutive RETRYABLE runs: initial + 3 retries on the
        // 30/60/120s ladder — the FAIL only fires when the budget dies, and
        // the LAST raw marker rides in the detail.
        let f = happy_runner();
        f.on(
            "exec -T bot node -",
            vec![exit(
                75,
                "RETRYABLE=1 HTTP=503 CODE=model_load_failed RETRY_AFTER=30\n",
                "",
            )],
        );
        let pauses = RefCell::new(0usize);
        let v = verify_deploy_with_pause(&f, &spec_docker(), &|_| *pauses.borrow_mut() += 1);
        let p = find(&v, "ai-hosts-probe");
        assert!(!p.pass);
        assert_eq!(
            f.call_count_containing("exec -T bot node -"),
            4,
            "initial + 3 retries: {:?}",
            f.calls()
        );
        assert_eq!(*pauses.borrow(), 4, "sample gap + exactly 3 ladder pauses");
        assert_eq!(
            p.detail,
            "infra retries exhausted (30/60/120s): RETRYABLE=1 HTTP=503 CODE=model_load_failed RETRY_AFTER=30"
        );
        assert_eq!(v.verdict, "FAIL");
        assert_eq!(v.exit_code(), 1);
    }

    #[test]
    fn probe_exit75_without_marker_is_retryable() {
        // Belt path: exit 75 with NO marker line (stderr/exit-code laundering
        // through the transport) still rides the ladder; the label falls back
        // to the NET exit75 reading.
        let f = happy_runner();
        f.on(
            "exec -T bot node -",
            vec![
                exit(75, "", "connect ECONNREFUSED"),
                ok_line("MODELS=3\nEMBED_DIM=1024\n"),
            ],
        );
        let pauses = RefCell::new(0usize);
        let v = verify_deploy_with_pause(&f, &spec_docker(), &|_| *pauses.borrow_mut() += 1);
        let p = find(&v, "ai-hosts-probe");
        assert!(p.pass, "{}", p.detail);
        assert!(
            p.detail
                .contains("recovered after retry 1 of 3 (infra: NET exit75)"),
            "{}",
            p.detail
        );
        assert_eq!(*pauses.borrow(), 2);
        assert_eq!(v.verdict, "PASS");
    }

    #[test]
    fn probe_dim_2560_fails_with_sushi_misroute_detail() {
        // A 2560-dim vector means the sushi CHAT endpoint is answering
        // /v1/embeddings — CONFIG defect: fail-fast, zero ladder pauses.
        let f = happy_runner();
        f.on(
            "exec -T bot node -",
            vec![ok_line("MODELS=3\nEMBED_DIM=2560\n")],
        );
        let pauses = RefCell::new(0usize);
        let v = verify_deploy_with_pause(&f, &spec_docker(), &|_| *pauses.borrow_mut() += 1);
        let p = find(&v, "ai-hosts-probe");
        assert!(!p.pass);
        assert_eq!(
            p.detail,
            "MODELS=3 EMBED_DIM=2560 expected=1024 — sushi misroute: embed host returned 2560-dim chat vectors"
        );
        assert_eq!(
            f.call_count_containing("exec -T bot node -"),
            1,
            "no retries for config defects"
        );
        assert_eq!(*pauses.borrow(), 1, "sample gap only");
        assert_eq!(v.verdict, "FAIL");
    }

    #[test]
    fn probe_missing_embedding_config_bakes_null_target() {
        // Node parity (verify-deploy.js:425): hostCfg readable but no
        // embedding host → EMBED_TARGET = null is baked and the probe STILL
        // runs; the probe names the missing config itself (exit 1 stderr).
        let f = happy_runner();
        f.on(
            "exec -T bot cat",
            vec![ok_line(
                "{\"aiMemoryEnabled\":true,\"sushiHost\":\"http://192.168.0.126:12345/v1\"}",
            )],
        );
        // The real probe against a null EMBED_TARGET exits 1 with its own
        // named stderr (PROBE_SRC line 4); the fake mirrors that exactly.
        f.on(
            "exec -T bot node -",
            vec![exit(
                1,
                "",
                "probe: no embedding host configured (memoryEmbeddingHost/vmlxHost)",
            )],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        let p = find(&v, "ai-hosts-probe");
        assert!(!p.pass, "{}", p.detail);
        assert!(p.detail.contains("probe exit 1"), "{}", p.detail);
        assert!(
            p.detail.contains("no embedding host configured"),
            "{}",
            p.detail
        );
        let stdin = f
            .stdin_for("exec -T bot node -")
            .expect("probe stdin payload");
        assert!(stdin.starts_with("const EMBED_TARGET = null;\n"), "{stdin}");
        assert_eq!(f.call_count_containing("exec -T bot node -"), 1);
        assert_eq!(v.verdict, "FAIL");
    }

    #[test]
    fn probe_discovers_hosts_from_config_json_not_env() {
        // First LIVE verify (2026-12-03): the prod compose layout never sets
        // SUSHI_HOST / MEMORY_EMBEDDING_HOST / VMLX_HOST — prod truth is the
        // bind-mounted /app/config/config.json (docs/deploy-host.md §5), the
        // same file Node read (verify-deploy.js:345 hostCfg → :425
        // embedEndpoint(hostCfg)). Env-based discovery failed the matcher on
        // every real deploy; the gate now shares the memory gate's parsed
        // config and never printenvs the AI hosts.
        let f = happy_runner();
        f.on(
            "exec -T bot cat",
            vec![ok_line(
                "{\"aiMemoryEnabled\":true,\"sushiHost\":\"http://192.168.0.126:12345/v1\",\"memoryEmbeddingHost\":\"http://192.168.0.159:8123/v1\"}"
            )],
        );
        let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
        let p = find(&v, "ai-hosts-probe");
        assert!(p.pass, "{}", p.detail);
        assert!(
            !f.calls().iter().any(|c| c.contains("printenv SUSHI_HOST")
                || c.contains("printenv MEMORY_EMBEDDING_HOST")
                || c.contains("printenv VMLX_HOST")),
            "AI hosts come from config.json, never printenv: {:?}",
            f.calls()
        );
        assert_eq!(
            f.call_count_containing("exec -T bot cat"),
            1,
            "one config read shared by both gates"
        );
        let stdin = f
            .stdin_for("exec -T bot node -")
            .expect("probe stdin payload");
        assert!(
            stdin
                .starts_with("const EMBED_TARGET = \"http://192.168.0.159:8123/v1/embeddings\";\n"),
            "{stdin}"
        );
        assert_eq!(v.verdict, "PASS");
    }

    #[test]
    fn probe_unparseable_success_fails_not_panic() {
        // exit 0 but the MODELS=/EMBED_DIM= contract lines missing or partial
        // → FAIL with the raw stdout tail, never a panic, never a retry
        // (config-defect class).
        for junk in [
            "",
            "no contract fields here\n",
            "MODELS=3\n",
            "MODELS=x EMBED_DIM=y\n",
        ] {
            let f = happy_runner();
            f.on("exec -T bot node -", vec![ok_line(junk)]);
            let v = verify_deploy_with_pause(&f, &spec_docker(), &noop);
            let p = find(&v, "ai-hosts-probe");
            assert!(!p.pass, "junk {junk:?}");
            assert!(
                p.detail.contains("probe output unparseable"),
                "junk {junk:?}: {}",
                p.detail
            );
            assert_eq!(
                f.call_count_containing("exec -T bot node -"),
                1,
                "junk {junk:?}"
            );
        }
    }
}
