//! DB-persisted settings (web UI, plans/web-ui-spec-2026-12-16 Q2/Q3).
//!
//! Persistence rule: settings are saved to the SQLite store and loaded by
//! the daemon on restart. `config/repos.toml` and `prompts/*.md` remain the
//! bootstrap SEED only; the web service never writes them (nor `compose.yaml`)
//! on the host — the daemon materializes the EFFECTIVE registry/prompts into
//! the container-local baked paths at boot, and the per-tick `[settings]`
//! re-read (11A §2) then sees the effective values with zero orchestrator
//! changes.
//!
//! Four additive tables (idempotent DDL in [`crate::sqlite`]):
//!
//! - `settings_seed` — baseline revision captured on first boot with an
//!   empty store (an actor `seed` audit row per key). Also carries one
//!   internal `__snapshot` row per repo (the full seed `RepoConfig` as JSON)
//!   so a save can re-validate the whole effective document without touching
//!   the file.
//! - `settings_values` — PENDING desired state; stores only operator-changed
//!   keys (diff-style: unchanged keys resolve from the seed, and the
//!   materialized file always carries the full effective document, so
//!   re-application is idempotent across container restarts).
//! - `settings_audit` — every save, seed, and clear (key, old, new, actor,
//!   timestamp).
//! - `settings_effective` — the single latest row: the daemon's boot-time
//!   snapshot of what it actually loaded (the honest "effective" source for
//!   the UI).
//!
//! Categories: `global` (`self_modification`, `max_parallel_tasks`), `repo`
//! (key `<repo>.<knob>`, tuning knobs only — security/policy fields stay a
//! registry/git change), `prompt` (key = file stem), `env` (key = env var
//! name; applied to the daemon process at boot).
//!
//! Validation lives in [`save`] BEFORE any write: a failed save writes
//! nothing (AC1). Per category the same invariants the parsers enforce hold:
//! global values parse as the `Settings` serde types, repo knobs are typed +
//! the full effective document re-serializes through `toml` and must pass
//! [`factory_core::repo::parse_registry`], prompt keys exist in the seed set
//! with non-empty text, env names match `^[A-Z][A-Z0-9_]*$` and reject
//! secret-shaped names and `FACTORY_DB`.

use std::collections::BTreeMap;

use chrono::Utc;
use factory_core::repo::{load_settings, parse_registry, RepoConfig, Settings as RegistrySettings};
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::{Store, StoreError};

/// The four settings categories (wire names stored in every table).
pub const CAT_GLOBAL: &str = "global";
pub const CAT_REPO: &str = "repo";
pub const CAT_PROMPT: &str = "prompt";
pub const CAT_ENV: &str = "env";

/// The per-repo knobs the web UI may edit: tuning knobs ONLY. Security and
/// policy fields (`checks`, `required_checks`, `ci_repro`, `reviewers`,
/// `protected_paths`, `env_allowlist`, `registries`, `egress_allow`,
/// `secrets`, `deploy`, identity fields) render read-only — a policy edit
/// stays a registry/git change. Deviation note: `pr_checklist` is NOT in
/// this set — it is a derived view (`required_checks` else `checks`, both
/// declared read-only here), so there is no honest storage location for an
/// edit to land in the effective document.
pub const EDITABLE_REPO_KNOBS: [&str; 4] = [
    "outcome_watch_days",
    "drift_warn_threshold",
    "verification_overhead_ratio_max",
    "spot_audit_every",
];

/// Suffix of the internal per-repo seed snapshot row (`<repo>.__snapshot`).
/// Never user-facing: rejected as an editable knob by the allowlist and
/// filtered out of every user-facing seed view.
const SNAPSHOT_SUFFIX: &str = ".__snapshot";

/// Substrings that mark an env NAME as secret-shaped (case-insensitive):
/// the web UI must never become a secret-injection channel (the value
/// rides the daemon process env, not the task sandbox).
const SECRET_NAME_HINTS: [&str; 5] = ["token", "secret", "pass", "api_key", "_key"];

/// The one env name the web UI may never move: the DB path.
const DENIED_ENV_NAMES: [&str; 1] = ["FACTORY_DB"];

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// A save was refused by validation: NOTHING was written (AC1).
    #[error("{category} setting {key}: {reason}")]
    Validation {
        category: String,
        key: String,
        reason: String,
    },
    #[error("store: {0}")]
    Store(#[from] StoreError),
    #[error("settings serialize: {0}")]
    Serialize(String),
}

impl SettingsError {
    fn validation(category: &str, key: &str, reason: impl Into<String>) -> Self {
        SettingsError::Validation {
            category: category.to_string(),
            key: key.to_string(),
            reason: reason.into(),
        }
    }
}

impl From<rusqlite::Error> for SettingsError {
    fn from(e: rusqlite::Error) -> Self {
        SettingsError::Store(StoreError::from(e))
    }
}

// ---- rows -----------------------------------------------------------------

/// One pending (`settings_values`) row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingSetting {
    pub category: String,
    pub key: String,
    pub value: String,
    pub updated_at: String,
    pub updated_by: String,
}

/// One seed-baseline (`settings_seed`) row, user-facing only (the internal
/// `__snapshot` rows never surface).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SeedRow {
    pub category: String,
    pub key: String,
    pub value: String,
}

/// One audit (`settings_audit`) row. `new_value: None` marks a clear
/// (rollback-to-seed of a knob the seed never set).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditRow {
    pub id: i64,
    pub at: String,
    pub actor: String,
    pub category: String,
    pub key: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
}

// ---- seed -------------------------------------------------------------------

/// Capture the baseline revision: seed rows + an actor `seed` audit row per
/// user-facing key. Idempotent — a non-empty `settings_seed` is a no-op, so
/// both the daemon and the web may call it (one winner: the check runs inside
/// a `BEGIN IMMEDIATE` transaction, the write lock held before any insert).
///
/// `prompt_files` maps a prompt key (file stem, `*.md` except `README.md`)
/// to the file text. The registry text is the baked `config/repos.toml`.
pub fn seed_if_empty(
    store: &Store,
    registry_text: &str,
    prompt_files: &BTreeMap<String, String>,
) -> Result<(), SettingsError> {
    let conn = store.conn()?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    let seeded = seed_inner(&conn, registry_text, prompt_files);
    match seeded {
        Ok(()) => conn.execute_batch("COMMIT;").map_err(SettingsError::from),
        Err(e) => {
            // Never leave the write lock held on an error path: an
            // un-committed BEGIN IMMEDIATE blocks the other side of the
            // store until busy_timeout expires.
            let _ = conn.execute_batch("ROLLBACK;");
            Err(e)
        }
    }
}

fn seed_inner(
    conn: &rusqlite::Connection,
    registry_text: &str,
    prompt_files: &BTreeMap<String, String>,
) -> Result<(), SettingsError> {
    let existing: i64 = conn.query_row("SELECT COUNT(*) FROM settings_seed", [], |r| r.get(0))?;
    if existing > 0 {
        return Ok(());
    }
    let repos = parse_registry(registry_text)
        .map_err(|e| SettingsError::Serialize(format!("seed registry does not parse: {e}")))?;
    let settings = load_settings(registry_text);
    let now = Utc::now().to_rfc3339();
    seed_row(
        conn,
        CAT_GLOBAL,
        "self_modification",
        &settings.self_modification.to_string(),
    )?;
    if let Some(cap) = settings.max_parallel_tasks {
        seed_row(conn, CAT_GLOBAL, "max_parallel_tasks", &cap.to_string())?;
    }
    for repo in &repos {
        // The full seed config (JSON) so a save can re-validate the whole
        // effective document without reading the file. Internal: the audit
        // pass below skips every `__snapshot` key.
        let snapshot =
            serde_json::to_string(repo).map_err(|e| SettingsError::Serialize(e.to_string()))?;
        conn.execute(
            "INSERT OR IGNORE INTO settings_seed (category, key, value) VALUES (?1, ?2, ?3)",
            params![
                CAT_REPO,
                format!("{}{SNAPSHOT_SUFFIX}", repo.name),
                snapshot
            ],
        )?;
        let knobs: [(&str, Option<String>); 4] = [
            (
                "outcome_watch_days",
                repo.outcome_watch_days.map(|v| v.to_string()),
            ),
            (
                "drift_warn_threshold",
                repo.drift_warn_threshold.map(|v| v.to_string()),
            ),
            (
                "verification_overhead_ratio_max",
                repo.verification_overhead_ratio_max.map(|v| v.to_string()),
            ),
            (
                "spot_audit_every",
                repo.spot_audit_every.map(|v| v.to_string()),
            ),
        ];
        for (knob, value) in knobs {
            if let Some(value) = value {
                seed_row(conn, CAT_REPO, &format!("{}.{knob}", repo.name), &value)?;
            }
        }
    }
    for (stem, text) in prompt_files {
        seed_row(conn, CAT_PROMPT, stem, text)?;
    }
    // One audit row per user-facing seed key, actor `seed`.
    let mut stmt = conn.prepare("SELECT category, key, value FROM settings_seed ORDER BY rowid")?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (category, key, value) in rows {
        if key.ends_with(SNAPSHOT_SUFFIX) {
            continue;
        }
        conn.execute(
            "INSERT INTO settings_audit (at, actor, category, key, old_value, new_value) \
             VALUES (?1, 'seed', ?2, ?3, NULL, ?4)",
            params![now, category, key, value],
        )?;
    }
    Ok(())
}

fn seed_row(
    conn: &rusqlite::Connection,
    category: &str,
    key: &str,
    value: &str,
) -> Result<(), SettingsError> {
    conn.execute(
        "INSERT OR IGNORE INTO settings_seed (category, key, value) VALUES (?1, ?2, ?3)",
        params![category, key, value],
    )?;
    Ok(())
}

// ---- save -------------------------------------------------------------------

/// Save one pending value: validate FIRST (a failed save writes nothing —
/// AC1), then the `settings_values` upsert + the audit row (old, new, actor,
/// timestamp) in one transaction.
pub fn save(
    store: &Store,
    category: &str,
    key: &str,
    value: &str,
    actor: &str,
) -> Result<(), SettingsError> {
    validate(store, category, key, value)?;
    let mut conn = store.conn()?;
    let now = Utc::now().to_rfc3339();
    let tx = conn.transaction()?;
    // The audit's `old` is the value the knob resolves from BEFORE this
    // write: the pending row when one exists, else the seed baseline — the
    // audit trail records the transition from what was actually effective.
    let old: Option<String> = tx
        .query_row(
            "SELECT value FROM settings_values WHERE category = ?1 AND key = ?2",
            params![category, key],
            |r| r.get(0),
        )
        .ok()
        .or_else(|| {
            tx.query_row(
                "SELECT value FROM settings_seed WHERE category = ?1 AND key = ?2",
                params![category, key],
                |r| r.get(0),
            )
            .ok()
        });
    tx.execute(
        "INSERT OR REPLACE INTO settings_values (category, key, value, updated_at, updated_by) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![category, key, value, now, actor],
    )?;
    tx.execute(
        "INSERT INTO settings_audit (at, actor, category, key, old_value, new_value) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![now, actor, category, key, old, value],
    )?;
    tx.commit()?;
    Ok(())
}

/// The validation gate, one rule set per category. Every rejection is a
/// `SettingsError::Validation` — the caller writes nothing.
fn validate(store: &Store, category: &str, key: &str, value: &str) -> Result<(), SettingsError> {
    match category {
        CAT_GLOBAL => match key {
            "self_modification" => {
                if value.parse::<bool>().is_err() {
                    return Err(SettingsError::validation(
                        category,
                        key,
                        "value must parse as bool (true/false) — the Settings serde type",
                    ));
                }
            }
            "max_parallel_tasks" => {
                if value.parse::<u64>().is_err() {
                    return Err(SettingsError::validation(
                        category,
                        key,
                        "value must parse as u64 — the Settings serde type",
                    ));
                }
            }
            other => {
                return Err(SettingsError::validation(
                    category,
                    other,
                    "unknown global key (only self_modification and max_parallel_tasks are editable)",
                ));
            }
        },
        CAT_REPO => {
            let (repo, knob) = split_repo_key(key).ok_or_else(|| {
                SettingsError::validation(category, key, "key must be <repo>.<knob>")
            })?;
            if !EDITABLE_REPO_KNOBS.contains(&knob) {
                return Err(SettingsError::validation(
                    category,
                    key,
                    format!(
                        "unknown or read-only repo knob (editable: {}); security/policy fields stay a registry/git change",
                        EDITABLE_REPO_KNOBS.join(", ")
                    ),
                ));
            }
            if seed_repo_snapshot(store, repo)?.is_none() {
                return Err(SettingsError::validation(
                    category,
                    key,
                    format!("repo {repo} is not in the seed registry"),
                ));
            }
            validate_repo_knob_value(repo, knob, value)?;
            // Full-document re-validation: apply ALL current overrides PLUS
            // the proposed one to the seed document, serialize via TOML, and
            // the registry parser must pass — "same invariants the parsers
            // enforce" is then structural, not asserted.
            revalidate_document(store, Some((category, key, value)))?;
        }
        CAT_PROMPT => {
            let known: Option<String> = store
                .conn()?
                .query_row(
                    "SELECT value FROM settings_seed WHERE category = ?1 AND key = ?2",
                    params![CAT_PROMPT, key],
                    |r| r.get(0),
                )
                .ok();
            if known.is_none() {
                return Err(SettingsError::validation(
                    category,
                    key,
                    "prompt key must exist in the seed set (*.md under the prompts dir, README.md excluded)",
                ));
            }
            if value.trim().is_empty() {
                return Err(SettingsError::validation(
                    category,
                    key,
                    "prompt text must not be empty",
                ));
            }
            if value.contains('\0') {
                return Err(SettingsError::validation(
                    category,
                    key,
                    "prompt text must not contain NUL",
                ));
            }
        }
        CAT_ENV => {
            validate_env_name(key)?;
            if value.contains('\n') || value.contains('\r') {
                return Err(SettingsError::validation(
                    category,
                    key,
                    "env value must be single-line",
                ));
            }
        }
        other => {
            return Err(SettingsError::validation(
                other,
                key,
                "unknown category (global, repo, prompt, env)",
            ));
        }
    }
    Ok(())
}

fn split_repo_key(key: &str) -> Option<(&str, &str)> {
    let (repo, knob) = key.rsplit_once('.')?;
    if repo.is_empty() || knob.is_empty() {
        None
    } else {
        Some((repo, knob))
    }
}

fn validate_repo_knob_value(repo: &str, knob: &str, value: &str) -> Result<(), SettingsError> {
    let parsed = match knob {
        "outcome_watch_days" => value.parse::<u32>().is_ok(),
        "drift_warn_threshold" | "verification_overhead_ratio_max" => {
            let f: f64 = value.parse().unwrap_or(f64::NAN);
            f.is_finite() && f >= 0.0
        }
        "spot_audit_every" => value.parse::<u64>().is_ok(),
        _ => false,
    };
    if parsed {
        Ok(())
    } else {
        Err(SettingsError::validation(
            CAT_REPO,
            &format!("{repo}.{knob}"),
            format!(
                "value does not parse as the knob's registry type ({}: {})",
                knob,
                match knob {
                    "outcome_watch_days" => "u32",
                    "drift_warn_threshold" | "verification_overhead_ratio_max" =>
                        "non-negative finite float",
                    _ => "u64",
                }
            ),
        ))
    }
}

/// Re-validate the whole effective document: seed baseline + every pending
/// override + the proposed save (when given), serialized through TOML, must
/// pass [`parse_registry`]. This is the structural form of "same invariants
/// the parsers enforce".
fn revalidate_document(
    store: &Store,
    proposed: Option<(&str, &str, &str)>,
) -> Result<(), SettingsError> {
    let (mut repos, mut settings) = seed_document(store)?;
    apply_pending(store, &mut repos, &mut settings, &mut BTreeMap::new())?;
    if let Some((category, key, value)) = proposed {
        match category {
            CAT_GLOBAL => apply_global(&mut settings, key, value)?,
            CAT_REPO => apply_repo(&mut repos, key, value)?,
            _ => {}
        }
    }
    let text = toml::to_string(&Doc {
        repos: &repos,
        settings: &settings,
    })
    .map_err(|e| SettingsError::Serialize(e.to_string()))?;
    parse_registry(&text).map_err(|e| {
        SettingsError::Serialize(format!("effective document fails registry parse: {e}"))
    })?;
    Ok(())
}

/// The document shape for TOML serialization: the same wrapper the registry
/// file carries (`[[repos]]` array + the optional `[settings]` table).
#[derive(Serialize)]
struct Doc<'a> {
    repos: &'a [RepoConfig],
    settings: &'a RegistrySettings,
}

/// Serialize the effective document to registry TOML (and prove it parses).
/// The daemon materializes this text into the container-local baked path at
/// boot; nothing else in the system writes it.
pub fn materialize_registry_text(
    repos: &[RepoConfig],
    settings: &RegistrySettings,
) -> Result<String, SettingsError> {
    let text = toml::to_string(&Doc { repos, settings })
        .map_err(|e| SettingsError::Serialize(e.to_string()))?;
    parse_registry(&text).map_err(|e| {
        SettingsError::Serialize(format!("effective document fails registry parse: {e}"))
    })?;
    Ok(text)
}

// ---- overlay ----------------------------------------------------------------

/// The effective document + the pending rows that produced it.
#[derive(Debug, Clone)]
pub struct Effective {
    pub repos: Vec<RepoConfig>,
    pub settings: RegistrySettings,
    pub prompts: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
    pub pending: Vec<PendingSetting>,
}

/// Pure core (no file IO): apply the pending `settings_values` deltas onto
/// the seed structs the caller parsed from the baked document. Tests call
/// this directly to "restart the loader" (AC2). Unknown repo/prompt refs in
/// a pending row are a loud error, never a silent skip.
pub fn overlay(
    store: &Store,
    seed_repos: &mut [RepoConfig],
    seed_settings: &mut RegistrySettings,
    seed_prompts: &mut BTreeMap<String, String>,
) -> Result<Effective, SettingsError> {
    let pending = pending_rows(store)?;
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for row in &pending {
        match row.category.as_str() {
            CAT_GLOBAL => apply_global(seed_settings, &row.key, &row.value)?,
            CAT_REPO => apply_repo(seed_repos, &row.key, &row.value)?,
            CAT_PROMPT => {
                if !seed_prompts.contains_key(&row.key) {
                    return Err(SettingsError::validation(
                        CAT_PROMPT,
                        &row.key,
                        "pending prompt key is not in the prompts dir",
                    ));
                }
                seed_prompts.insert(row.key.clone(), row.value.clone());
            }
            CAT_ENV => {
                validate_env_name(&row.key)?;
                env.insert(row.key.clone(), row.value.clone());
            }
            other => {
                return Err(SettingsError::validation(
                    other,
                    &row.key,
                    "unknown category in pending values",
                ));
            }
        }
    }
    Ok(Effective {
        repos: seed_repos.to_vec(),
        settings: seed_settings.clone(),
        prompts: seed_prompts.clone(),
        env,
        pending,
    })
}

fn apply_global(
    settings: &mut RegistrySettings,
    key: &str,
    value: &str,
) -> Result<(), SettingsError> {
    match key {
        "self_modification" => {
            settings.self_modification = value.parse().map_err(|_| {
                SettingsError::validation(CAT_GLOBAL, key, "stored value does not parse as bool")
            })?;
        }
        "max_parallel_tasks" => {
            settings.max_parallel_tasks = Some(value.parse().map_err(|_| {
                SettingsError::validation(CAT_GLOBAL, key, "stored value does not parse as u64")
            })?);
        }
        other => {
            return Err(SettingsError::validation(
                CAT_GLOBAL,
                other,
                "unknown global key in pending values",
            ));
        }
    }
    Ok(())
}

fn apply_repo(repos: &mut [RepoConfig], key: &str, value: &str) -> Result<(), SettingsError> {
    let (repo, knob) = split_repo_key(key)
        .ok_or_else(|| SettingsError::validation(CAT_REPO, key, "key must be <repo>.<knob>"))?;
    validate_repo_knob_value(repo, knob, value)?;
    let cfg = repos.iter_mut().find(|c| c.name == repo).ok_or_else(|| {
        SettingsError::validation(CAT_REPO, key, format!("repo {repo} is not in the document"))
    })?;
    match knob {
        "outcome_watch_days" => cfg.outcome_watch_days = Some(value.parse().expect("validated")),
        "drift_warn_threshold" => {
            cfg.drift_warn_threshold = Some(value.parse().expect("validated"))
        }
        "verification_overhead_ratio_max" => {
            cfg.verification_overhead_ratio_max = Some(value.parse().expect("validated"))
        }
        "spot_audit_every" => cfg.spot_audit_every = Some(value.parse().expect("validated")),
        _ => unreachable!("knob allowlist checked in validate_repo_knob_value"),
    }
    Ok(())
}

/// Apply every pending row onto the seed document (repos + settings +
/// prompts). Shared by [`overlay`] and the save-time re-validation.
fn apply_pending(
    store: &Store,
    repos: &mut [RepoConfig],
    settings: &mut RegistrySettings,
    prompts: &mut BTreeMap<String, String>,
) -> Result<(), SettingsError> {
    for row in pending_rows(store)? {
        match row.category.as_str() {
            CAT_GLOBAL => apply_global(settings, &row.key, &row.value)?,
            CAT_REPO => apply_repo(repos, &row.key, &row.value)?,
            CAT_PROMPT => {
                prompts.insert(row.key.clone(), row.value.clone());
            }
            CAT_ENV => {}
            other => {
                return Err(SettingsError::validation(
                    other,
                    &row.key,
                    "unknown category in pending values",
                ));
            }
        }
    }
    Ok(())
}

// ---- boot snapshot -------------------------------------------------------------

/// The daemon's boot-time snapshot of the effective document: what it
/// actually loaded, the honest "effective" source for the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectivePayload {
    pub repos: Vec<RepoConfig>,
    pub settings: RegistrySettings,
    pub prompts: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BootSnapshot {
    pub applied_at: String,
    pub payload: EffectivePayload,
}

/// Record the boot snapshot (single latest row; the daemon writes it after
/// materializing the effective document).
pub fn record_boot_snapshot(store: &Store, effective: &Effective) -> Result<(), SettingsError> {
    let payload = EffectivePayload {
        repos: effective.repos.clone(),
        settings: effective.settings.clone(),
        prompts: effective.prompts.clone(),
        env: effective.env.clone(),
    };
    let json =
        serde_json::to_string(&payload).map_err(|e| SettingsError::Serialize(e.to_string()))?;
    let conn = store.conn()?;
    conn.execute(
        "INSERT OR REPLACE INTO settings_effective (slot, applied_at, payload_json) \
         VALUES (1, ?1, ?2)",
        params![Utc::now().to_rfc3339(), json],
    )?;
    Ok(())
}

/// The latest boot snapshot, if the daemon has booted at least once.
pub fn boot_snapshot(store: &Store) -> Result<Option<BootSnapshot>, SettingsError> {
    let conn = store.conn()?;
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT applied_at, payload_json FROM settings_effective WHERE slot = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let Some((applied_at, json)) = row else {
        return Ok(None);
    };
    let payload: EffectivePayload = serde_json::from_str(&json)
        .map_err(|e| SettingsError::Serialize(format!("boot snapshot payload: {e}")))?;
    Ok(Some(BootSnapshot {
        applied_at,
        payload,
    }))
}

// ---- env overrides (daemon boot) ------------------------------------------------

/// Apply the saved `env` rows to THIS process (the daemon, single-threaded
/// at boot — edition 2021 `set_var`), before anything reads the env. The
/// deny-list is enforced at save time; re-checked here as defense in depth.
/// Returns the applied names (for the boot log).
pub fn apply_env_overrides(store: &Store) -> Result<Vec<String>, SettingsError> {
    let mut names = Vec::new();
    for row in pending_rows(store)? {
        if row.category != CAT_ENV {
            continue;
        }
        validate_env_name(&row.key)?;
        std::env::set_var(&row.key, &row.value);
        names.push(row.key);
    }
    Ok(names)
}

fn validate_env_name(name: &str) -> Result<(), SettingsError> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_uppercase());
    let rest_ok = chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if !first_ok || !rest_ok {
        return Err(SettingsError::validation(
            CAT_ENV,
            name,
            "env name must match ^[A-Z][A-Z0-9_]*$",
        ));
    }
    let lower = name.to_lowercase();
    if SECRET_NAME_HINTS.iter().any(|hint| lower.contains(hint)) {
        return Err(SettingsError::validation(
            CAT_ENV,
            name,
            "secret-shaped env names are rejected (the web UI is never a secret-injection channel)",
        ));
    }
    if DENIED_ENV_NAMES.contains(&name) {
        return Err(SettingsError::validation(
            CAT_ENV,
            name,
            "the DB path must never move",
        ));
    }
    Ok(())
}

// ---- rollback -------------------------------------------------------------------

/// The revision a rollback restores: the seed baseline, or any prior audit
/// revision. Both ride the same validate→audit path as [`save`], so
/// pending-restart semantics are preserved (still nothing is applied live).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackTo {
    Seed,
    Audit(i64),
}

/// Roll one key back: re-save the target revision's value through the same
/// validate→audit path. A target that does not exist (the seed never set the
/// knob, or an audit row recorded a clear) CLEARS the pending override — the
/// effective value then resolves from the seed again.
pub fn rollback(
    store: &Store,
    category: &str,
    key: &str,
    to: RollbackTo,
    actor: &str,
) -> Result<(), SettingsError> {
    let target: Option<String> = match to {
        RollbackTo::Seed => store
            .conn()?
            .query_row(
                "SELECT value FROM settings_seed WHERE category = ?1 AND key = ?2",
                params![category, key],
                |r| r.get(0),
            )
            .ok(),
        RollbackTo::Audit(id) => {
            let row: Option<Option<String>> = store
                .conn()?
                .query_row(
                    "SELECT new_value FROM settings_audit WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .ok();
            let Some(row) = row else {
                return Err(SettingsError::validation(
                    category,
                    key,
                    format!("no audit revision {id}"),
                ));
            };
            row
        }
    };
    match target {
        Some(value) => {
            validate(store, category, key, &value)?;
            save(store, category, key, &value, actor)
        }
        None => clear_pending(store, category, key, actor),
    }
}

/// Clear a pending override with an audit row (`new_value` NULL = the knob
/// resolves from the seed again).
fn clear_pending(
    store: &Store,
    category: &str,
    key: &str,
    actor: &str,
) -> Result<(), SettingsError> {
    let mut conn = store.conn()?;
    let now = Utc::now().to_rfc3339();
    let tx = conn.transaction()?;
    // Same `old` semantics as [`save`]: pending row, else seed baseline.
    let old: Option<String> = tx
        .query_row(
            "SELECT value FROM settings_values WHERE category = ?1 AND key = ?2",
            params![category, key],
            |r| r.get(0),
        )
        .ok()
        .or_else(|| {
            tx.query_row(
                "SELECT value FROM settings_seed WHERE category = ?1 AND key = ?2",
                params![category, key],
                |r| r.get(0),
            )
            .ok()
        });
    tx.execute(
        "DELETE FROM settings_values WHERE category = ?1 AND key = ?2",
        params![category, key],
    )?;
    tx.execute(
        "INSERT INTO settings_audit (at, actor, category, key, old_value, new_value) \
         VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
        params![now, actor, category, key, old],
    )?;
    tx.commit()?;
    Ok(())
}

// ---- effective view + reads ---------------------------------------------------------

/// A pending key whose value differs from the effective one (the key the UI
/// badges "pending restart").
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DriftKey {
    pub category: String,
    pub key: String,
    pub pending: Option<String>,
    pub effective: Option<String>,
}

/// What the settings page renders: the boot snapshot (effective), the
/// pending rows, the seed baseline, and the drift flags between them.
#[derive(Debug, Clone, Serialize)]
pub struct EffectiveView {
    pub snapshot: Option<BootSnapshot>,
    pub pending: Vec<PendingSetting>,
    pub seed: Vec<SeedRow>,
    pub drift: Vec<DriftKey>,
}

/// The UI's settings model: effective (boot snapshot, else seed) vs pending
/// (saved, awaits restart) shown distinctly, with drift flags.
pub fn effective_view(store: &Store) -> Result<EffectiveView, SettingsError> {
    let snapshot = boot_snapshot(store)?;
    let pending = pending_rows(store)?;
    let seed = seed_rows(store)?;
    let mut drift = Vec::new();
    for row in &pending {
        let effective = effective_value(snapshot.as_ref(), &seed, row);
        if effective.as_deref() != Some(row.value.as_str()) {
            drift.push(DriftKey {
                category: row.category.clone(),
                key: row.key.clone(),
                pending: Some(row.value.clone()),
                effective,
            });
        }
    }
    Ok(EffectiveView {
        snapshot,
        pending,
        seed,
        drift,
    })
}

/// The effective value for one pending key: the boot snapshot when one
/// exists, else the seed baseline. `None` = the key resolved from serde
/// defaults (absent everywhere).
fn effective_value(
    snapshot: Option<&BootSnapshot>,
    seed: &[SeedRow],
    row: &PendingSetting,
) -> Option<String> {
    if let Some(snap) = snapshot {
        if let Some(value) = snapshot_value(snap, row) {
            return Some(value);
        }
    }
    seed.iter()
        .find(|s| s.category == row.category && s.key == row.key)
        .map(|s| s.value.clone())
}

fn snapshot_value(snap: &BootSnapshot, row: &PendingSetting) -> Option<String> {
    let p = &snap.payload;
    match row.category.as_str() {
        CAT_GLOBAL => match row.key.as_str() {
            "self_modification" => Some(p.settings.self_modification.to_string()),
            "max_parallel_tasks" => p.settings.max_parallel_tasks.map(|v| v.to_string()),
            _ => None,
        },
        CAT_REPO => {
            let (repo, knob) = split_repo_key(&row.key)?;
            let cfg = p.repos.iter().find(|c| c.name == repo)?;
            match knob {
                "outcome_watch_days" => cfg.outcome_watch_days.map(|v| v.to_string()),
                "drift_warn_threshold" => cfg.drift_warn_threshold.map(|v| v.to_string()),
                "verification_overhead_ratio_max" => {
                    cfg.verification_overhead_ratio_max.map(|v| v.to_string())
                }
                "spot_audit_every" => cfg.spot_audit_every.map(|v| v.to_string()),
                _ => None,
            }
        }
        CAT_PROMPT => p.prompts.get(&row.key).cloned(),
        CAT_ENV => p.env.get(&row.key).cloned(),
        _ => None,
    }
}

/// Recent audit rows, newest first (the settings page's history pane).
pub fn audit_history(store: &Store, limit: usize) -> Result<Vec<AuditRow>, SettingsError> {
    let conn = store.conn()?;
    let mut stmt = conn.prepare(
        "SELECT id, at, actor, category, key, old_value, new_value \
         FROM settings_audit ORDER BY id DESC LIMIT ?1",
    )?;
    let rows = stmt
        .query_map(params![limit as i64], |r| {
            Ok(AuditRow {
                id: r.get(0)?,
                at: r.get(1)?,
                actor: r.get(2)?,
                category: r.get(3)?,
                key: r.get(4)?,
                old_value: r.get(5)?,
                new_value: r.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// All pending rows, insertion-stable order.
pub fn pending_rows(store: &Store) -> Result<Vec<PendingSetting>, SettingsError> {
    let conn = store.conn()?;
    let mut stmt = conn.prepare(
        "SELECT category, key, value, updated_at, updated_by FROM settings_values ORDER BY rowid",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(PendingSetting {
                category: r.get(0)?,
                key: r.get(1)?,
                value: r.get(2)?,
                updated_at: r.get(3)?,
                updated_by: r.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// User-facing seed rows (the internal `__snapshot` rows never surface).
pub fn seed_rows(store: &Store) -> Result<Vec<SeedRow>, SettingsError> {
    let conn = store.conn()?;
    let mut stmt = conn.prepare("SELECT category, key, value FROM settings_seed ORDER BY rowid")?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .filter_map(|r| r.ok())
        .filter(|(category, key, _): &(String, String, String)| {
            // Only the repo category carries internal snapshots.
            !(category == CAT_REPO && key.ends_with(SNAPSHOT_SUFFIX))
        })
        .map(|(category, key, value)| SeedRow {
            category,
            key,
            value,
        })
        .collect();
    Ok(rows)
}

/// True when any pending row affects the registry document (global/repo):
/// the daemon materializes the registry text only in that case, so an
/// empty (or env/prompt-only) store leaves the baked file untouched.
pub fn has_document_overrides(store: &Store) -> Result<bool, SettingsError> {
    let conn = store.conn()?;
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM settings_values WHERE category IN (?1, ?2)",
        params![CAT_GLOBAL, CAT_REPO],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// True when any pending row affects the prompt files.
pub fn has_prompt_overrides(store: &Store) -> Result<bool, SettingsError> {
    let conn = store.conn()?;
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM settings_values WHERE category = ?1",
        params![CAT_PROMPT],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// The seed document: repos from their `__snapshot` rows (seed order),
/// settings from the global seed rows.
fn seed_document(store: &Store) -> Result<(Vec<RepoConfig>, RegistrySettings), SettingsError> {
    let conn = store.conn()?;
    let mut stmt =
        conn.prepare("SELECT key, value FROM settings_seed WHERE category = ?1 ORDER BY rowid")?;
    let rows = stmt
        .query_map(params![CAT_REPO], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut repos = Vec::new();
    for (key, raw) in rows {
        // Exact suffix match in Rust: LIKE's `_` is a single-char wildcard,
        // so a SQL-side pattern would be fuzzier than the key itself.
        if !key.ends_with(SNAPSHOT_SUFFIX) {
            continue;
        }
        repos.push(
            serde_json::from_str::<RepoConfig>(&raw).map_err(|e| {
                SettingsError::Serialize(format!("seed repo snapshot for {key}: {e}"))
            })?,
        );
    }
    let settings = seed_settings_from_rows(&conn)?;
    Ok((repos, settings))
}

fn seed_settings_from_rows(conn: &rusqlite::Connection) -> Result<RegistrySettings, SettingsError> {
    let rows = seed_rows_of(conn, CAT_GLOBAL)?;
    let mut self_modification = None;
    let mut max_parallel_tasks = None;
    for row in rows {
        match row.key.as_str() {
            "self_modification" => {
                self_modification = Some(row.value.parse::<bool>().map_err(|e| {
                    SettingsError::Serialize(format!("seed self_modification: {e}"))
                })?);
            }
            "max_parallel_tasks" => {
                max_parallel_tasks = Some(row.value.parse::<u64>().map_err(|e| {
                    SettingsError::Serialize(format!("seed max_parallel_tasks: {e}"))
                })?);
            }
            _ => {}
        }
    }
    Ok(RegistrySettings {
        self_modification: self_modification.unwrap_or(false),
        max_parallel_tasks,
        // pr_cap (the PR-ceiling knob) is not a settings-store key: the
        // daemon reads it from the baked registry (worker's throttle);
        // the boot-snapshot view omits it until the store models it.
        pr_cap: None,
        // yolo_mode (owner directive 2026-12-16) is likewise not a
        // settings-store key yet: the daemon re-reads the baked registry
        // every tick; the boot-snapshot view omits it until the store
        // models it (same candidate follow-up as pr_cap).
        yolo_mode: false,
    })
}

fn seed_rows_of(
    conn: &rusqlite::Connection,
    category: &str,
) -> Result<Vec<SeedRow>, SettingsError> {
    let mut stmt = conn.prepare(
        "SELECT category, key, value FROM settings_seed WHERE category = ?1 ORDER BY rowid",
    )?;
    let rows = stmt
        .query_map(params![category], |r| {
            Ok(SeedRow {
                category: r.get(0)?,
                key: r.get(1)?,
                value: r.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The full seed `RepoConfig` JSON for one repo, if it is in the seed.
fn seed_repo_snapshot(store: &Store, repo: &str) -> Result<Option<String>, SettingsError> {
    let conn = store.conn()?;
    let row: Option<String> = conn
        .query_row(
            "SELECT value FROM settings_seed WHERE category = ?1 AND key = ?2",
            params![CAT_REPO, format!("{repo}{SNAPSHOT_SUFFIX}")],
            |r| r.get(0),
        )
        .ok();
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGISTRY: &str = r#"
[settings]
self_modification = false
max_parallel_tasks = 2

[[repos]]
name = "testrepo"
github = { owner = "t", repo = "r" }
checkout = "/src/r"
base_branch = "master"
runner_image = "img"
checks = ["true"]
protected_paths = []
env_allowlist = []
worktrees_root = "/wt"
required_checks = ["ci"]
reviewers = ["correctness"]
registries = ["crates.io"]
egress_allow = []
secrets = []
outcome_watch_days = 7
drift_warn_threshold = 0.4
verification_overhead_ratio_max = 3.0
spot_audit_every = 10
"#;

    fn prompts() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("planner".to_string(), "plan text".to_string()),
            ("implementer".to_string(), "impl text".to_string()),
            ("qa".to_string(), "qa text".to_string()),
        ])
    }

    struct TempDb(std::path::PathBuf);
    impl TempDb {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "factory-settings-{tag}-{}-{n}.sqlite3",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            TempDb(path)
        }
        fn open(&self) -> Store {
            Store::open(&self.0).expect("open temp store")
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
            let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
        }
    }

    fn counts(store: &Store) -> (i64, i64) {
        let conn = store.conn().unwrap();
        let values: i64 = conn
            .query_row("SELECT COUNT(*) FROM settings_values", [], |r| r.get(0))
            .unwrap();
        let audit: i64 = conn
            .query_row("SELECT COUNT(*) FROM settings_audit", [], |r| r.get(0))
            .unwrap();
        (values, audit)
    }

    /// AC1/AC2: seed → save → audit → overlay round-trip. The overlay runs
    /// twice ("restart the loader") and reads back the same effective value;
    /// the seed baseline is byte-unchanged (the store never writes files).
    #[test]
    fn seed_save_audit_overlay_roundtrip() {
        let db = TempDb::new("roundtrip");
        let store = db.open();
        seed_if_empty(&store, REGISTRY, &prompts()).unwrap();
        // Idempotent: a second seed is a no-op (same row counts).
        let seeded = seed_rows(&store).unwrap();
        seed_if_empty(&store, REGISTRY, &prompts()).unwrap();
        assert_eq!(seeded, seed_rows(&store).unwrap());

        save(&store, CAT_GLOBAL, "max_parallel_tasks", "7", "operator").unwrap();

        // Overlay #1: effective = 7.
        let mut repos = parse_registry(REGISTRY).unwrap();
        let mut settings = load_settings(REGISTRY);
        let mut pr = prompts();
        let eff1 = overlay(&store, &mut repos, &mut settings, &mut pr).unwrap();
        assert_eq!(eff1.settings.max_parallel_tasks(), 7);
        // Overlay #2 ("restart the loader"): same value, seed text unchanged.
        let mut repos2 = parse_registry(REGISTRY).unwrap();
        let mut settings2 = load_settings(REGISTRY);
        let mut pr2 = prompts();
        let eff2 = overlay(&store, &mut repos2, &mut settings2, &mut pr2).unwrap();
        assert_eq!(eff2.settings.max_parallel_tasks(), 7);
        // The seed baseline rows are byte-unchanged (max_parallel_tasks
        // still carries the baked 2).
        let seed_cap = seed_rows(&store)
            .unwrap()
            .into_iter()
            .find(|s| s.key == "max_parallel_tasks")
            .expect("seed row");
        assert_eq!(seed_cap.value, "2");
        // The audit row carries old/new/actor.
        let audit = audit_history(&store, 10).unwrap();
        let save_row = audit
            .iter()
            .find(|a| a.actor == "operator" && a.key == "max_parallel_tasks")
            .expect("audit row");
        assert_eq!(save_row.old_value.as_deref(), Some("2"));
        assert_eq!(save_row.new_value.as_deref(), Some("7"));
        // Repo knob + prompt overlay paths.
        save(
            &store,
            CAT_REPO,
            "testrepo.drift_warn_threshold",
            "0.9",
            "operator",
        )
        .unwrap();
        save(&store, CAT_PROMPT, "planner", "new plan text", "operator").unwrap();
        let mut repos3 = parse_registry(REGISTRY).unwrap();
        let mut settings3 = load_settings(REGISTRY);
        let mut pr3 = prompts();
        let eff3 = overlay(&store, &mut repos3, &mut settings3, &mut pr3).unwrap();
        assert_eq!(
            factory_core::repo::find(&eff3.repos, "testrepo")
                .expect("repo")
                .drift_warn_threshold(),
            0.9
        );
        assert_eq!(eff3.prompts["planner"], "new plan text");
        // The materialized document re-parses (structural parser invariant).
        let text = materialize_registry_text(&eff3.repos, &eff3.settings).unwrap();
        assert!(parse_registry(&text).is_ok());
    }

    /// AC1: a failed validation writes NOTHING — settings_values and
    /// settings_audit counts are unchanged for every rejected shape.
    #[test]
    fn validation_rejection_writes_nothing() {
        let db = TempDb::new("reject");
        let store = db.open();
        seed_if_empty(&store, REGISTRY, &prompts()).unwrap();
        let before = counts(&store);
        let rejects: [(&str, &str, &str); 6] = [
            (CAT_GLOBAL, "max_parallel_tasks", "many"),
            (CAT_GLOBAL, "invented_key", "true"),
            (CAT_REPO, "testrepo.secrets", "[]"), // policy field: read-only
            (CAT_REPO, "ghostrepo.outcome_watch_days", "7"),
            (CAT_PROMPT, "planner", "   "),
            (CAT_ENV, "GITHUB_TOKEN", "x"),
        ];
        for (category, key, value) in rejects {
            let err = save(&store, category, key, value, "operator").expect_err("must be rejected");
            assert!(matches!(err, SettingsError::Validation { .. }), "{err}");
        }
        // FACTORY_DB is denied even though it matches the name shape.
        assert!(save(&store, CAT_ENV, "FACTORY_DB", "/elsewhere", "operator").is_err());
        assert_eq!(counts(&store), before);
        // A valid save after the rejections still works (no half-state).
        save(&store, CAT_GLOBAL, "max_parallel_tasks", "3", "operator").unwrap();
        assert_eq!(counts(&store).0, before.0 + 1);
    }

    /// AC1: effective-vs-pending — a saved override differs from the boot
    /// snapshot; `effective_view` reports pending≠effective; after a fresh
    /// boot snapshot it reports effective==pending.
    #[test]
    fn effective_vs_pending() {
        let db = TempDb::new("effview");
        let store = db.open();
        seed_if_empty(&store, REGISTRY, &prompts()).unwrap();
        // Boot snapshot at the seed values.
        let mut repos = parse_registry(REGISTRY).unwrap();
        let mut settings = load_settings(REGISTRY);
        let mut pr = prompts();
        let eff = overlay(&store, &mut repos, &mut settings, &mut pr).unwrap();
        record_boot_snapshot(&store, &eff).unwrap();

        // Pending differs from the snapshot → drift flagged.
        save(&store, CAT_GLOBAL, "max_parallel_tasks", "9", "operator").unwrap();
        let view = effective_view(&store).unwrap();
        assert_eq!(view.drift.len(), 1);
        assert_eq!(view.drift[0].key, "max_parallel_tasks");
        assert_eq!(view.drift[0].pending.as_deref(), Some("9"));
        assert_eq!(view.drift[0].effective.as_deref(), Some("2"));

        // Re-boot (overlay + snapshot): effective == pending, no drift.
        let mut repos2 = parse_registry(REGISTRY).unwrap();
        let mut settings2 = load_settings(REGISTRY);
        let mut pr2 = prompts();
        let eff2 = overlay(&store, &mut repos2, &mut settings2, &mut pr2).unwrap();
        record_boot_snapshot(&store, &eff2).unwrap();
        let view2 = effective_view(&store).unwrap();
        assert!(view2.drift.is_empty());
    }

    /// Rollback to the seed revision and to an audit revision, both via the
    /// validate→audit path; pending-restart semantics preserved.
    #[test]
    fn rollback_seed_and_audit() {
        let db = TempDb::new("rollback");
        let store = db.open();
        seed_if_empty(&store, REGISTRY, &prompts()).unwrap();
        save(&store, CAT_GLOBAL, "max_parallel_tasks", "5", "operator").unwrap();
        save(&store, CAT_GLOBAL, "max_parallel_tasks", "8", "operator").unwrap();
        let audit = audit_history(&store, 10).unwrap();
        let first_save = audit
            .iter()
            .find(|a| a.actor == "operator" && a.old_value.as_deref() == Some("2"))
            .expect("first save audit row")
            .id;

        // Roll back to the audit revision that set 5.
        rollback(
            &store,
            CAT_GLOBAL,
            "max_parallel_tasks",
            RollbackTo::Audit(first_save),
            "operator",
        )
        .unwrap();
        assert_eq!(pending_rows(&store).unwrap()[0].value, "5");

        // Roll back to the seed revision: the value returns to the baked 2.
        rollback(
            &store,
            CAT_GLOBAL,
            "max_parallel_tasks",
            RollbackTo::Seed,
            "operator",
        )
        .unwrap();
        assert_eq!(pending_rows(&store).unwrap()[0].value, "2");

        // A key the seed never set (prompt "qa" exists; use a global that
        // the seed omitted): clearing semantics — rollback-to-seed of an
        // override with no seed row clears the pending row.
        let conn = store.conn().unwrap();
        conn.execute(
            "DELETE FROM settings_seed WHERE category = 'global' AND key = 'max_parallel_tasks'",
            [],
        )
        .unwrap();
        drop(conn);
        rollback(
            &store,
            CAT_GLOBAL,
            "max_parallel_tasks",
            RollbackTo::Seed,
            "operator",
        )
        .unwrap();
        assert!(pending_rows(&store).unwrap().is_empty());
    }

    /// Env category: deny-listed names rejected, idempotent seed, and the
    /// env rows land in the Effective for the daemon's boot application.
    #[test]
    fn env_denylist_and_idempotent_seed() {
        let db = TempDb::new("env");
        let store = db.open();
        for bad in [
            "GITHUB_TOKEN",
            "SECRET_THING",
            "MY_API_KEY",
            "pass_word",
            "FACTORY_DB",
            "lower_name",
            "9LUCKY",
        ] {
            assert!(
                save(&store, CAT_ENV, bad, "v", "operator").is_err(),
                "{bad} must be rejected"
            );
        }
        assert!(save(&store, CAT_ENV, "FACTORY_EXTRA_NOTE", "hello", "operator").is_ok());
        assert!(save(&store, CAT_ENV, "FACTORY_MULTILINE", "a\nb", "operator").is_err());
        // Idempotent seed: twice = one baseline.
        seed_if_empty(&store, REGISTRY, &prompts()).unwrap();
        let seeded = seed_rows(&store).unwrap();
        seed_if_empty(&store, REGISTRY, &prompts()).unwrap();
        assert_eq!(seeded, seed_rows(&store).unwrap());
        // The env row is visible to the overlay (daemon boot application).
        let mut repos = parse_registry(REGISTRY).unwrap();
        let mut settings = load_settings(REGISTRY);
        let mut pr = prompts();
        let eff = overlay(&store, &mut repos, &mut settings, &mut pr).unwrap();
        assert_eq!(eff.env["FACTORY_EXTRA_NOTE"], "hello");
        // apply_env_overrides re-checks the deny-list (defense in depth)
        // and applies the valid row.
        let applied = apply_env_overrides(&store).unwrap();
        assert_eq!(applied, vec!["FACTORY_EXTRA_NOTE".to_string()]);
        assert_eq!(std::env::var("FACTORY_EXTRA_NOTE").unwrap(), "hello");
        std::env::remove_var("FACTORY_EXTRA_NOTE");
    }
}
