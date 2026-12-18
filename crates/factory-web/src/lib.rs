//! `factory-web` — the web interface (docs/web-ui.md,
//! plans/web-ui-spec-2026-12-16): dashboards, task actions, settings
//! editing. One Rust HTTP service off the `factory:local` image,
//! compose-network-internal port 4380 only (Q9: NO published port by
//! construction); Caddy is the only entry point (Q4: TLS + auth terminate
//! there, the identity header names the actor).
//!
//! Persistence discipline (Q3): every read and write goes through
//! `factory-store` (transactions on the shared WAL volume); the service
//! NEVER writes `config/repos.toml`, `prompts/`, or `compose.yaml` — the
//! daemon materializes saved settings into the container-local baked paths
//! at boot. Task actions append the same events with the same dedup keys the
//! CLI appends through `factory_core::state::apply` — never ad-hoc SQL to
//! task tables; illegal transitions come back 409 with nothing written.
//!
//! Zero external dependencies beyond the workspace set: the HTTP/1.1 server
//! is hand-rolled over `std::net` (see [`server`]).

pub mod api;
pub mod judge;
pub mod metrics;
pub mod server;
pub mod settings_api;
pub mod tasks;

use std::path::PathBuf;
use std::sync::Arc;

use factory_store::Store;

/// The compose-network-internal listen port (Q9).
pub const DEFAULT_PORT: u16 = 4380;

pub struct Config {
    pub store: Store,
    pub port: u16,
    /// The registry knob for the board's gate fields (the CLI's `pick`
    /// ladder: flag, `$FACTORY_CONFIG`, `/opt/factory/config/repos.toml`,
    /// `config/repos.toml`). Read-only here — the web never writes it.
    pub config: Option<PathBuf>,
    /// The checkout whose `eval/judge-report-*.tsv` feed the judge block
    /// (read-only mount).
    pub checkout: PathBuf,
}

/// The acting identity header (lowercased): the Caddy-authenticated identity
/// when present, else `web` (spec §"Access and deployment").
pub const DEFAULT_ACTOR_HEADER: &str = "x-forwarded-user";

/// Bind and serve until the listener fails. Blocks (the compose service's
/// process lifetime IS the service).
pub fn serve(cfg: Config) -> Result<(), String> {
    let actor_header = std::env::var("FACTORY_WEB_ACTOR_HEADER")
        .ok()
        .map(|h| h.trim().to_lowercase())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| DEFAULT_ACTOR_HEADER.to_string());
    let state = Arc::new(api::WebState {
        store: cfg.store,
        config: cfg.config,
        checkout: cfg.checkout,
        actor_header,
    });
    let listener = std::net::TcpListener::bind(("0.0.0.0", cfg.port))
        .map_err(|e| format!("bind 0.0.0.0:{}: {e}", cfg.port))?;
    println!(
        "factory-web: listening on 0.0.0.0:{} (compose-network internal; Caddy is the only entry point)",
        cfg.port
    );
    server::serve(listener, Arc::new(move |req| api::handle(&state, req)))
        .map_err(|e| format!("serve: {e}"))
}
