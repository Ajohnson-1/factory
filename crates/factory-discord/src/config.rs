//! Discord bridge config (14A): daemon-side only. The bot token is read
//! from a secret file (like the daemon's `github_token`), never from the
//! config text itself, and the allowlist + per-repo channel IDs live here
//! — NOT in `repos.toml`, which task containers can read (11A §2: a
//! Discord reply that appends `PlanApproved` is a privilege surface, so
//! its authorization data stays out of agent reach). The optional
//! `[permissions]` table narrows each allowlisted user to an exact
//! permission set (the per-person matrix, 14A §5/§7); an absent entry
//! keeps the full set, so every pre-matrix config behaves identically.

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

/// One permission class per verb family the bridge exposes (14A §5,
/// gap 12). Snake-case spellings are the config keys AND the
/// refusal-note text (`as_str` keeps the two honest without serde).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// `/status` — the ephemeral task board.
    Status,
    /// `/run` — queue a new task.
    Run,
    /// Thread replies: answers AND plan-thread change notes (both feed
    /// the planner; neither decides).
    Answer,
    /// Approve + Reject buttons — one plan-decision class; a user who
    /// can't Approve can only stall, never advance.
    Approve,
    /// Resume / Abandon escalation buttons + the 15A §5.2 Open-PR
    /// confirm (an escalation-side park resolution).
    Escalate,
    /// Security Ack — the most dangerous verb after Approve (8A §5),
    /// gets its own permission.
    Ack,
}

impl Permission {
    /// The config spelling of this permission.
    pub fn as_str(self) -> &'static str {
        match self {
            Permission::Status => "status",
            Permission::Run => "run",
            Permission::Answer => "answer",
            Permission::Approve => "approve",
            Permission::Escalate => "escalate",
            Permission::Ack => "ack",
        }
    }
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
    /// Optional per-person narrowing (14A §5, gap 12): user ID → the
    /// EXACT permission set that user keeps. Membership (`allowlist`)
    /// stays the gate; this only narrows. An allowlisted user with no
    /// entry keeps the full set (byte-compatible with every legacy
    /// config); an empty list keeps none.
    #[serde(default)]
    pub permissions: BTreeMap<String, Vec<Permission>>,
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
        for user in cfg.permissions.keys() {
            if !cfg.allowlist.iter().any(|u| u == user) {
                // Dead policy never runs: a permissions entry for a
                // stranger would silently do nothing, so the sidecar
                // refuses to boot instead.
                return Err(BridgeError::Config {
                    path: path.to_path_buf(),
                    reason: format!("permissions entry `{user}` is not allowlisted"),
                });
            }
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

    /// The second half of authorization: membership (`authorized`) first,
    /// then this. An absent entry keeps the full set; a present entry is
    /// exact — listed permissions granted, everything else denied (an
    /// empty list denies everything).
    pub fn permission_granted(&self, user_id: &str, perm: Permission) -> bool {
        self.permissions
            .get(user_id)
            .is_none_or(|list| list.contains(&perm))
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
            permissions: BTreeMap::new(),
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

    // ---- Per-person permission matrix (14A §5, gap 12) ----

    fn load_cfg(tag: &str, text: &str) -> Result<BridgeConfig, BridgeError> {
        let dir =
            std::env::temp_dir().join(format!("factory-discord-cfg-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bridge.toml");
        std::fs::write(&path, text).unwrap();
        BridgeConfig::load(&path)
    }

    const ALL_PERMS: [Permission; 6] = [
        Permission::Status,
        Permission::Run,
        Permission::Answer,
        Permission::Approve,
        Permission::Escalate,
        Permission::Ack,
    ];

    #[test]
    fn legacy_allowlist_grants_every_permission() {
        // Flat allowlist, no [permissions] table: byte-compatible with
        // every pre-matrix config — every member keeps the full set.
        let c = cfg();
        assert!(c.permissions.is_empty());
        for perm in ALL_PERMS {
            assert!(
                c.permission_granted("u1", perm),
                "legacy config must grant {perm:?}"
            );
        }
    }

    #[test]
    fn permissions_table_narrows_a_listed_user() {
        let c = load_cfg(
            "narrow",
            r#"
guild_id = "g1"
allowlist = ["u1", "u2"]

[permissions]
"u2" = ["status", "answer"]
"#,
        )
        .unwrap();
        for perm in ALL_PERMS {
            assert!(
                c.permission_granted("u1", perm),
                "absent entry keeps the full set ({perm:?})"
            );
            let expected = matches!(perm, Permission::Status | Permission::Answer);
            assert_eq!(
                c.permission_granted("u2", perm),
                expected,
                "listed user vs {perm:?}"
            );
        }
    }

    #[test]
    fn unknown_permission_spelling_fails_boot() {
        let err = load_cfg(
            "unknown",
            r#"
guild_id = "g1"
allowlist = ["u1"]

[permissions]
"u1" = ["approvee"]
"#,
        )
        .unwrap_err();
        assert!(matches!(err, BridgeError::Config { .. }), "got {err:?}");
    }

    #[test]
    fn permissions_key_outside_allowlist_fails_boot() {
        let err = load_cfg(
            "not-allowlisted",
            r#"
guild_id = "g1"
allowlist = ["u1"]

[permissions]
"u9" = ["status"]
"#,
        )
        .unwrap_err();
        assert!(matches!(err, BridgeError::Config { .. }), "got {err:?}");
    }

    #[test]
    fn empty_list_denies_everything_absent_entry_grants_everything() {
        let c = load_cfg(
            "empty",
            r#"
guild_id = "g1"
allowlist = ["u1", "u2"]

[permissions]
"u1" = []
"#,
        )
        .unwrap();
        for perm in ALL_PERMS {
            assert!(
                !c.permission_granted("u1", perm),
                "empty list denies {perm:?}"
            );
            assert!(
                c.permission_granted("u2", perm),
                "absent entry grants {perm:?}"
            );
        }
    }
}
