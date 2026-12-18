//! Factory ↔ Discord bridge (docs/specs/14A): posts a context packet
//! (embed + buttons + thread) whenever a task parks needing a human,
//! and turns allowlisted thread replies / button clicks back into the
//! same store appends the CLI performs. Runs as its own compose service
//! (`factory discord-bridge`) against the shared SQLite volume; the
//! daemon never touches Discord.

pub mod bridge;
pub mod client;
pub mod config;
pub mod diagram;
pub mod embed;
pub mod gateway;

pub use bridge::{run_bridge, Bridge};
pub use client::DiscordClient;
pub use config::{BridgeConfig, Permission};

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("config {path}: {reason}")]
    Config {
        path: std::path::PathBuf,
        reason: String,
    },
    #[error("discord api: {0}")]
    Discord(String),
    #[error("store: {0}")]
    Store(#[from] factory_store::StoreError),
}
