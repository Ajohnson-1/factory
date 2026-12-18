//! Discord gateway (websocket) inbound path (14A §4): hand-rolled
//! IDENTIFY/RESUME + heartbeat over `tokio-tungstenite` — the bridge
//! needs exactly two dispatch types (`MESSAGE_CREATE` for thread
//! replies, `INTERACTION_CREATE` for buttons), so a full framework
//! (serenity) would be a large dependency for a narrow surface.
//!
//! Requires the privileged MESSAGE_CONTENT intent (32768), enabled on
//! the bot application in the Discord developer portal — without it,
//! thread reply contents arrive empty and the bridge stays post-only.
//! `parse_dispatch` is pure and unit-tested against fixture payloads;
//! the socket loop is thin glue around it.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::client;
use crate::BridgeError;

/// One inbound event the bridge acts on. Everything else the gateway
/// sends (presence, guild sync, …) is dropped at parse time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inbound {
    Reply {
        message_id: String,
        author_id: String,
        guild_id: Option<String>,
        /// Thread id the reply was posted in.
        channel_id: String,
        content: String,
    },
    Button {
        interaction_id: String,
        interaction_token: String,
        author_id: String,
        guild_id: Option<String>,
        /// Parent channel the button message lives in.
        channel_id: String,
        /// The message carrying the button (for component stripping).
        message_id: String,
        custom_id: String,
    },
    Command {
        interaction_id: String,
        interaction_token: String,
        author_id: String,
        guild_id: Option<String>,
        /// Channel the command was invoked in.
        channel_id: String,
        name: String,
        /// Options as (name, value) pairs; integer options (type 4) are
        /// stringified at parse time.
        options: Vec<(String, String)>,
    },
}

fn s(v: &Value) -> Option<String> {
    v.as_str().map(|x| x.to_string())
}

/// Parse one gateway dispatch payload (`{t, d}`) into an `Inbound`.
/// Bot-authored messages are dropped here (our own posts echo back);
/// authorization is the bridge's job, not the parser's.
pub fn parse_dispatch(payload: &Value) -> Option<Inbound> {
    let t = payload["t"].as_str()?;
    let d = &payload["d"];
    match t {
        "MESSAGE_CREATE" => {
            if d["author"]["bot"].as_bool().unwrap_or(false) {
                return None;
            }
            Some(Inbound::Reply {
                message_id: s(&d["id"])?,
                author_id: s(&d["author"]["id"])?,
                guild_id: s(&d["guild_id"]),
                channel_id: s(&d["channel_id"])?,
                content: d["content"].as_str().unwrap_or_default().to_string(),
            })
        }
        "INTERACTION_CREATE" => {
            let user = if d["member"]["user"]["id"].as_str().is_some() {
                &d["member"]["user"]
            } else {
                &d["user"]
            };
            match d["type"].as_i64() {
                // type 3 = MESSAGE_COMPONENT (button click).
                Some(3) => Some(Inbound::Button {
                    interaction_id: s(&d["id"])?,
                    interaction_token: s(&d["token"])?,
                    author_id: s(&user["id"])?,
                    guild_id: s(&d["guild_id"]),
                    channel_id: s(&d["message"]["channel_id"])?,
                    message_id: s(&d["message"]["id"])?,
                    custom_id: s(&d["data"]["custom_id"])?,
                }),
                // type 2 = APPLICATION_COMMAND (slash): guild-level
                // commands carry channel_id at the dispatch level; string
                // (type 3) and integer (type 4) options become name/value
                // pairs — integers stringified here, the bridge re-parses
                // the numeric ones (e.g. /ask's task id).
                Some(2) => {
                    let mut options = Vec::new();
                    if let Some(arr) = d["data"]["options"].as_array() {
                        for o in arr {
                            let value = match o["type"].as_i64() {
                                Some(3) => o["value"].as_str().map(str::to_string),
                                Some(4) => o["value"].as_i64().map(|n| n.to_string()),
                                _ => None,
                            };
                            if let (Some(n), Some(value)) = (o["name"].as_str(), value) {
                                options.push((n.to_string(), value));
                            }
                        }
                    }
                    Some(Inbound::Command {
                        interaction_id: s(&d["id"])?,
                        interaction_token: s(&d["token"])?,
                        author_id: s(&user["id"])?,
                        guild_id: s(&d["guild_id"]),
                        channel_id: s(&d["channel_id"])?,
                        name: s(&d["data"]["name"])?,
                        options,
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// GUILDS | GUILD_MESSAGES | MESSAGE_CONTENT (privileged, see module doc).
const INTENTS: u32 = (1 << 0) | (1 << 9) | (1 << 15);

/// `wss://gateway.discord.gg` → `wss://gateway.discord.gg/` (query is
/// appended by the caller). Pure + tested: the empty-path form 400s.
fn ensure_path(base: &str) -> String {
    if base.ends_with('/') {
        base.to_string()
    } else {
        format!("{base}/")
    }
}

struct Session {
    id: Option<String>,
    resume_url: Option<String>,
    seq: Option<i64>,
}

/// Connect (or resume) and forward parsed dispatches to `tx` forever,
/// reconnecting with capped backoff. Returns only on channel close
/// (bridge shutdown) — transient socket errors reconnect internally.
pub async fn run_gateway(token: String, tx: mpsc::Sender<Inbound>) {
    let mut session = Session {
        id: None,
        resume_url: None,
        seq: None,
    };
    let mut backoff = 2u64;
    loop {
        match connect_once(&token, &mut session, &tx).await {
            Ok(()) => backoff = 2,
            Err(e) => eprintln!("factory-discord gateway: {e} (reconnect in {backoff}s)"),
        }
        if tx.is_closed() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(60);
    }
}

async fn connect_once(
    token: &str,
    session: &mut Session,
    tx: &mpsc::Sender<Inbound>,
) -> Result<(), BridgeError> {
    let base = match &session.resume_url {
        Some(u) => u.clone(),
        None => client::gateway_url(token).await?,
    };
    // `/gateway/bot` returns `wss://gateway.discord.gg` with NO path;
    // appending the query directly (`…gg?v=10`) gets the upgrade
    // rejected with HTTP 400 (live smoke). Normalize to `/?v=10…`.
    let url = format!("{}?v=10&encoding=json", ensure_path(&base));
    let (ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .map_err(|e| BridgeError::Discord(format!("gateway connect: {e}")))?;
    let (mut write, mut read) = ws.split();
    let mut heartbeat: Option<tokio::time::Interval> = None;
    let mut identified = false;
    loop {
        tokio::select! {
            msg = read.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => return Err(BridgeError::Discord(format!("gateway read: {e}"))),
                    None => return Ok(()),
                };
                let text = match msg {
                    WsMessage::Text(t) => t,
                    WsMessage::Close(_) => return Ok(()),
                    _ => continue,
                };
                let v: Value = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if let Some(seq) = v["s"].as_i64() {
                    session.seq = Some(seq);
                }
                match v["op"].as_i64().unwrap_or(-1) {
                    10 => {
                        // Hello: heartbeat cadence, then IDENTIFY or RESUME.
                        let ms = v["d"]["heartbeat_interval"].as_u64().unwrap_or(41_250);
                        heartbeat = Some(tokio::time::interval(std::time::Duration::from_millis(ms)));
                        let payload = match (&session.id, session.seq) {
                            (Some(id), Some(seq)) => json!({
                                "op": 6,
                                "d": { "token": token, "session_id": id, "seq": seq },
                            }),
                            _ => json!({
                                "op": 2,
                                "d": {
                                    "token": token,
                                    "intents": INTENTS,
                                    "properties": {
                                        "os": "linux",
                                        "browser": "factory-discord",
                                        "device": "factory-discord",
                                    },
                                },
                            }),
                        };
                        identified = true;
                        write.send(WsMessage::Text(payload.to_string().into())).await
                            .map_err(|e| BridgeError::Discord(format!("gateway write: {e}")))?;
                    }
                    0 => {
                        if v["t"].as_str() == Some("READY") {
                            session.id = s(&v["d"]["session_id"]);
                            session.resume_url = s(&v["d"]["resume_gateway_url"]);
                        }
                        if let Some(ev) = parse_dispatch(&v) {
                            if tx.send(ev).await.is_err() {
                                return Ok(()); // bridge gone: shut down
                            }
                        }
                    }
                    7 => return Ok(()), // server requests reconnect (resume)
                    9 => {
                        // Invalid session: forget it, next connect identifies fresh.
                        session.id = None;
                        session.seq = None;
                        session.resume_url = None;
                        return Ok(());
                    }
                    _ => {
                        let _ = identified;
                    }
                }
            }
            _ = async {
                match &mut heartbeat {
                    Some(h) => h.tick().await,
                    None => std::future::pending().await,
                }
            } => {
                let payload = json!({ "op": 1, "d": session.seq });
                write.send(WsMessage::Text(payload.to_string().into())).await
                    .map_err(|e| BridgeError::Discord(format!("gateway heartbeat: {e}")))?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_thread_reply() {
        let v = json!({
            "op": 0, "t": "MESSAGE_CREATE",
            "d": {
                "id": "m1", "content": "use redis",
                "channel_id": "th1", "guild_id": "g1",
                "author": { "id": "u1", "bot": false },
            }
        });
        assert_eq!(
            parse_dispatch(&v),
            Some(Inbound::Reply {
                message_id: "m1".into(),
                author_id: "u1".into(),
                guild_id: Some("g1".into()),
                channel_id: "th1".into(),
                content: "use redis".into(),
            })
        );
    }

    #[test]
    fn drops_bot_messages_and_unrelated_dispatches() {
        let bot = json!({
            "t": "MESSAGE_CREATE",
            "d": { "id": "m2", "content": " ourselves", "channel_id": "th1",
                   "guild_id": "g1", "author": { "id": "bot", "bot": true } }
        });
        assert_eq!(parse_dispatch(&bot), None);
        let presence = json!({ "t": "PRESENCE_UPDATE", "d": {} });
        assert_eq!(parse_dispatch(&presence), None);
    }

    #[test]
    fn parses_button_guild_member() {
        let v = json!({
            "op": 0, "t": "INTERACTION_CREATE",
            "d": {
                "id": "i1", "token": "tok1", "type": 3, "guild_id": "g1",
                "member": { "user": { "id": "u9" } },
                "data": { "custom_id": "fct:approve:42:7:3" },
                "message": { "id": "msg1", "channel_id": "c1" },
            }
        });
        assert_eq!(
            parse_dispatch(&v),
            Some(Inbound::Button {
                interaction_id: "i1".into(),
                interaction_token: "tok1".into(),
                author_id: "u9".into(),
                guild_id: Some("g1".into()),
                channel_id: "c1".into(),
                message_id: "msg1".into(),
                custom_id: "fct:approve:42:7:3".into(),
            })
        );
    }

    #[test]
    fn drops_non_component_interactions() {
        let v = json!({
            "t": "INTERACTION_CREATE",
            "d": { "id": "i2", "token": "t", "type": 2,
                   "data": { "custom_id": "x" }, "user": { "id": "u1" },
                   "message": { "id": "m", "channel_id": "c" } }
        });
        assert_eq!(parse_dispatch(&v), None);
    }

    #[test]
    fn ensure_path_adds_slash() {
        assert_eq!(
            ensure_path("wss://gateway.discord.gg"),
            "wss://gateway.discord.gg/"
        );
        assert_eq!(
            ensure_path("wss://gateway.discord.gg/"),
            "wss://gateway.discord.gg/"
        );
    }

    #[test]
    fn parses_application_command() {
        let v = json!({
            "t": "INTERACTION_CREATE",
            "d": { "id": "i9", "token": "tk", "type": 2, "guild_id": "g1", "channel_id": "c9",
                   "member": { "user": { "id": "u9" } },
                   "data": { "name": "run",
                             "options": [ {"name": "prompt", "type": 3, "value": "fix X"},
                                          {"name": "repo", "type": 3, "value": "factory"} ] } }
        });
        assert_eq!(
            parse_dispatch(&v),
            Some(Inbound::Command {
                interaction_id: "i9".into(),
                interaction_token: "tk".into(),
                author_id: "u9".into(),
                guild_id: Some("g1".into()),
                channel_id: "c9".into(),
                name: "run".into(),
                options: vec![
                    ("prompt".to_string(), "fix X".to_string()),
                    ("repo".to_string(), "factory".to_string())
                ],
            })
        );
    }

    #[test]
    fn parses_application_command_integer_option() {
        let v = json!({
            "t": "INTERACTION_CREATE",
            "d": { "id": "i10", "token": "tk", "type": 2, "guild_id": "g1", "channel_id": "c9",
                   "member": { "user": { "id": "u9" } },
                   "data": { "name": "ask",
                             "options": [ {"name": "question", "type": 3, "value": "why slow?"},
                                          {"name": "task", "type": 4, "value": 42} ] } }
        });
        assert_eq!(
            parse_dispatch(&v),
            Some(Inbound::Command {
                interaction_id: "i10".into(),
                interaction_token: "tk".into(),
                author_id: "u9".into(),
                guild_id: Some("g1".into()),
                channel_id: "c9".into(),
                name: "ask".into(),
                options: vec![
                    ("question".to_string(), "why slow?".to_string()),
                    ("task".to_string(), "42".to_string())
                ],
            })
        );
    }
}
