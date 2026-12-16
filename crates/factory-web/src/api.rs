//! Routing + JSON handlers + actor extraction + error mapping.
//!
//! Error discipline (spec: "every error body names the store/validation
//! message verbatim, TUI voice precedent"): `StoreError::Transition` → 409
//! (the illegal transition wrote nothing), settings validation → 400, unknown
//! route/id → 404, everything else → 500.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use factory_core::repo::{load_settings, parse_registry, RepoConfig};
use factory_store::{settings, Store, StoreError};
use serde_json::json;

use crate::server::{Request, Response};

pub struct WebState {
    pub store: Store,
    /// The registry knob (the CLI's `pick` ladder). The board reads it for
    /// the gate fields ONLY — the web never writes it.
    pub config: Option<PathBuf>,
    pub checkout: PathBuf,
    /// The header carrying the Caddy-authenticated identity (lowercased).
    pub actor_header: String,
}

/// The acting identity: the first value of the configured header when
/// present, else `web` (spec). Sanitized to the `actor_id` character set —
/// the header rides the audit trail, and a header is not a trusted identity
/// beyond what Caddy puts there.
pub fn actor_for(state: &WebState, req: &Request) -> String {
    let raw = req.header(&state.actor_header).unwrap_or("web");
    let first = raw.split(',').next().unwrap_or("web").trim();
    let cleaned: String = first
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "web".to_string()
    } else {
        cleaned
    }
}

/// The effective repos for the board/metrics: the boot snapshot's repos when
/// the daemon has booted (the honest effective), else the baked registry
/// overlaid with the pending values. Read-only; failure degrades to an empty
/// list (the board renders without gate fields rather than dying).
pub fn effective_repos(state: &WebState) -> Vec<RepoConfig> {
    if let Ok(Some(snap)) = settings::boot_snapshot(&state.store) {
        return snap.payload.repos;
    }
    let Some(text) = registry_text(state.config.as_deref()) else {
        return Vec::new();
    };
    let Ok(mut repos) = parse_registry(&text) else {
        return Vec::new();
    };
    let mut settings_doc = load_settings(&text);
    let mut prompts = std::collections::BTreeMap::new();
    match settings::overlay(&state.store, &mut repos, &mut settings_doc, &mut prompts) {
        Ok(eff) => eff.repos,
        Err(_) => repos,
    }
}

/// The registry read for the gate fields: the CLI's `pick` ladder (flag,
/// `$FACTORY_CONFIG`, the two installed locations).
fn registry_text(explicit: Option<&Path>) -> Option<String> {
    let path = match explicit {
        Some(p) => p.to_path_buf(),
        None => {
            if let Ok(v) = std::env::var("FACTORY_CONFIG") {
                PathBuf::from(v)
            } else {
                let candidates = ["/opt/factory/config/repos.toml", "config/repos.toml"];
                let mut chosen = PathBuf::from(candidates[candidates.len() - 1]);
                for c in candidates {
                    let p = PathBuf::from(c);
                    if p.exists() {
                        chosen = p;
                        break;
                    }
                }
                chosen
            }
        }
    };
    std::fs::read_to_string(path).ok()
}

/// Store error → HTTP: a rejected transition is a 409 (the event was never
/// written, the projection stands), everything else is a 500.
pub fn store_error(e: &StoreError) -> Response {
    match e {
        StoreError::Transition(t) => Response::error(409, &t.to_string()),
        other => Response::error(500, &other.to_string()),
    }
}

/// The settings route: `/api/settings/{category}/{key}[/rollback]`.
fn settings_route(path: &str) -> Option<(String, String, bool)> {
    let rest = path.strip_prefix("/api/settings/")?;
    let mut segs = rest.split('/');
    let category = segs.next()?.to_string();
    let key = segs.next()?.to_string();
    if category.is_empty() || key.is_empty() {
        return None;
    }
    let rollback = match segs.next() {
        None => false,
        Some("rollback") => true,
        Some(_) => return None,
    };
    if segs.next().is_some() {
        return None;
    }
    Some((category, key, rollback))
}

pub fn handle(state: &Arc<WebState>, req: Request) -> Response {
    let path = req.path.clone();
    let path = path.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    match (req.method.as_str(), path) {
        ("GET", "/") | ("GET", "/index.html") => Response::text(
            200,
            "text/html; charset=utf-8",
            include_str!("static/index.html"),
        ),
        ("GET", "/api/health") => Response::json(200, &json!({ "status": "ok" })),
        ("GET", "/api/metrics") => crate::metrics::dashboard(state),
        ("GET", "/api/tasks") => crate::tasks::list(state, &req),
        ("GET", p) if p.starts_with("/api/tasks/") => {
            match p["/api/tasks/".len()..].parse::<u64>() {
                Ok(id) => crate::tasks::detail(state, id),
                Err(_) => Response::error(404, "not found"),
            }
        }
        ("POST", p) if p.starts_with("/api/tasks/") && p.ends_with("/actions") => {
            let raw = &p["/api/tasks/".len()..p.len() - "/actions".len()];
            match raw.parse::<u64>() {
                Ok(id) => crate::tasks::action(state, &req, id),
                Err(_) => Response::error(404, "not found"),
            }
        }
        ("GET", "/api/settings") => crate::settings_api::get(state),
        ("PUT", p) => match settings_route(p) {
            Some((category, key, false)) => crate::settings_api::put(state, &req, &category, &key),
            _ => Response::error(404, "not found"),
        },
        ("POST", p) => match settings_route(p) {
            Some((category, key, true)) => {
                crate::settings_api::rollback(state, &req, &category, &key)
            }
            _ => Response::error(404, "not found"),
        },
        _ => Response::error(404, "not found"),
    }
}
