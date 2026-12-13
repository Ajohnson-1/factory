//! Discord bridge config (14A): daemon-side only. The bot token is read
//! from a secret file (like the daemon's `github_token`), never from the
//! config text itself, and the allowlist + per-repo channel IDs live here
//! — NOT in `repos.toml`, which task containers can read (11A §2: a
//! Discord reply that appends `PlanApproved` is a privilege surface, so
//! its authorization data stays out of agent reach).

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::BridgeError;

fn default_token_file() -> String {
    "/run/secrets/discord_bot_token".into()
}

fn default_poll_secs() -> u64 {
    5
}

#[derive(Debug, Clone, Deserialize)]
pub struct BridgeConfig {
    /// Guild (server) the bridge operates in. Every inbound event is
    /// checked against it: a bot invited anywhere else acts nowhere.
    pub guild_id: String,
    /// Path to the file holding the dedicated bot token (trimmed on read).
    #[serde(default = "default_token_file")]
    pub token_file: String,
    /// Registry repo name → Discord channel ID. A repo with no entry
    /// keeps its outbox rows pending and loud in the bridge log (14A §4 —
    /// an unconfigured channel is a config error, never a silent drop).
    #[serde(default)]
    pub channels: BTreeMap<String, String>,
    /// Discord user IDs allowed to answer/approve. Recorded in events as
    /// `discord:<id>`; everyone else's messages and clicks are ignored.
    #[serde(default)]
    pub allowlist: Vec<String>,
    /// Outbox drain / resolution-sweep period, seconds.
    #[serde(default = "default_poll_secs")]
    pub poll_secs: u64,
}

impl BridgeConfig {
    pub fn load(path: &Path) -> Result<Self, BridgeError> {
        let text = std::fs::read_to_string(path).map_err(|e| BridgeError::Config {
            path: path.to_path_buf(),
            reason: format!("cannot read: {e}"),
        })?;
        let cfg: BridgeConfig = toml::from_str(&text).map_err(|e| BridgeError::Config {
            path: path.to_path_buf(),
            reason: format!("unparseable: {e}"),
        })?;
        if cfg.guild_id.trim().is_empty() {
            return Err(BridgeError::Config {
                path: path.to_path_buf(),
                reason: "guild_id is required".into(),
            });
        }
        if cfg.allowlist.is_empty() {
            // An empty allowlist would make the bridge post-only and mute
            // every human — almost certainly a config mistake, and a
            // fail-closed one is the honest boot behaviour.
            return Err(BridgeError::Config {
                path: path.to_path_buf(),
                reason: "allowlist is empty: no one could ever answer".into(),
            });
        }
        Ok(cfg)
    }

    pub fn token(&self) -> Result<String, BridgeError> {
        let path = Path::new(&self.token_file);
        let raw = std::fs::read_to_string(path).map_err(|e| BridgeError::Config {
            path: path.to_path_buf(),
            reason: format!("cannot read bot token: {e}"),
        })?;
        let token = raw.trim().to_string();
        if token.is_empty() {
            return Err(BridgeError::Config {
                path: path.to_path_buf(),
                reason: "bot token file is empty".into(),
            });
        }
        Ok(token)
    }

    pub fn channel_for(&self, repo: &str) -> Option<&str> {
        self.channels.get(repo).map(|s| s.as_str())
    }

    /// The one authorization check every inbound path runs: allowlisted
    /// user AND our guild. DMs (no guild) never authorize.
    pub fn authorized(&self, user_id: &str, guild_id: Option<&str>) -> bool {
        guild_id == Some(self.guild_id.as_str()) && self.allowlist.iter().any(|u| u == user_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> BridgeConfig {
        BridgeConfig {
            guild_id: "g1".into(),
            token_file: default_token_file(),
            channels: BTreeMap::from([("discordmod".to_string(), "c1".to_string())]),
            allowlist: vec!["u1".into()],
            poll_secs: 5,
        }
    }

    #[test]
    fn authorize_requires_allowlist_and_guild() {
        let c = cfg();
        assert!(c.authorized("u1", Some("g1")));
        assert!(!c.authorized("u2", Some("g1")), "not allowlisted");
        assert!(!c.authorized("u1", Some("g2")), "wrong guild");
        assert!(!c.authorized("u1", None), "DMs never authorize");
    }

    #[test]
    fn channel_lookup_per_repo() {
        let c = cfg();
        assert_eq!(c.channel_for("discordmod"), Some("c1"));
        assert_eq!(c.channel_for("factory"), None);
    }
}
