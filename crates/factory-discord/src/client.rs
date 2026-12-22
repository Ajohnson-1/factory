//! Discord REST client behind a trait (14A §6): the bridge logic is
//! generic over `DiscordClient`, production uses `RestClient`, tests use
//! a recording fake — the same seam discipline as `GistClient` in
//! `factory-github`. Async fn in trait with a generic bridge parameter
//! (never `dyn`), so no async-trait dep is needed.

use std::time::Duration;

use serde_json::{json, Value};

use crate::BridgeError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedMessage {
    pub id: String,
}

#[allow(async_fn_in_trait)]
pub trait DiscordClient {
    /// POST a message payload to a channel (or thread) id.
    async fn post_message(
        &self,
        channel_id: &str,
        payload: Value,
    ) -> Result<PostedMessage, BridgeError>;

    /// Post a message with a file attachment (the packet diagram). The
    /// default ignores the file so test fakes need no change; RestClient
    /// uploads multipart with the embed referencing the attachment.
    async fn post_message_with_file(
        &self,
        channel_id: &str,
        payload: Value,
        _filename: &str,
        _bytes: &[u8],
    ) -> Result<PostedMessage, BridgeError> {
        self.post_message(channel_id, payload).await
    }

    /// Create a (public) thread on a message; returns the thread id.
    async fn create_thread(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
    ) -> Result<String, BridgeError>;

    /// Edit a message's components (used to strip buttons at resolve).
    async fn edit_message_components(
        &self,
        channel_id: &str,
        message_id: &str,
        components: Value,
    ) -> Result<(), BridgeError>;

    /// Answer an interaction ephemerally (type 4 callback, flag 64): the
    /// payload data (content and/or embeds), already shaped by the caller.
    async fn respond_interaction(
        &self,
        interaction_id: &str,
        interaction_token: &str,
        data: Value,
    ) -> Result<(), BridgeError>;
}

/// Discord bot auth scheme. Pure so a unit test pins it — the FakeClient
/// in bridge tests never sees the wire format (the live smoke caught a
/// `Bearer` regression that every fake missed).
fn authorization_value(token: &str) -> String {
    format!("Bot {token}")
}

const API_BASE: &str = "https://discord.com/api/v10";

pub struct RestClient {
    http: reqwest::Client,
    token: String,
}

impl RestClient {
    pub fn new(token: String) -> Result<Self, BridgeError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| BridgeError::Discord(format!("http client: {e}")))?;
        Ok(RestClient { http, token })
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, BridgeError> {
        // Discord bot tokens authenticate as `Bot <token>` — reqwest's
        // `bearer_auth` sends `Bearer`, which Discord rejects with 401
        // (caught live in the 14A smoke; unit fakes never saw the wire).
        let mut req = self
            .http
            .request(method, format!("{API_BASE}{path}"))
            .header("Authorization", authorization_value(&self.token))
            .header("Content-Type", "application/json");
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| BridgeError::Discord(format!("{path}: {e}")))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(BridgeError::Discord(format!(
                "{path}: HTTP {status}: {}",
                truncate(&text, 400)
            )));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| BridgeError::Discord(format!("{path}: {e}")))
    }

    /// Multipart POST (Discord file uploads): payload_json plus
    /// files[0]. Hand-rolled boundary (diagram bytes are ours and
    /// cannot contain it) so no extra reqwest feature is needed.
    async fn request_multipart(
        &self,
        path: &str,
        payload: Value,
        filename: &str,
        bytes: &[u8],
    ) -> Result<Value, BridgeError> {
        const BOUNDARY: &str = "factoryboundary42";
        let mut body = Vec::new();
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n{}\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"files[0]\"; filename=\"{}\"\r\nContent-Type: image/svg+xml\r\n\r\n",
                payload,
                filename
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
        let resp = self
            .http
            .request(reqwest::Method::POST, format!("{API_BASE}{path}"))
            .header("Authorization", authorization_value(&self.token))
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(body)
            .send()
            .await
            .map_err(|e| BridgeError::Discord(format!("{path}: {e}")))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(BridgeError::Discord(format!(
                "{path}: HTTP {status}: {}",
                truncate(&text, 400)
            )));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| BridgeError::Discord(format!("{path}: {e}")))
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

impl DiscordClient for RestClient {
    async fn post_message(
        &self,
        channel_id: &str,
        payload: Value,
    ) -> Result<PostedMessage, BridgeError> {
        let v = self
            .request(
                reqwest::Method::POST,
                &format!("/channels/{channel_id}/messages"),
                Some(payload),
            )
            .await?;
        let id = v["id"].as_str().unwrap_or_default().to_string();
        if id.is_empty() {
            return Err(BridgeError::Discord(
                "post_message: response carried no id".into(),
            ));
        }
        Ok(PostedMessage { id })
    }

    async fn post_message_with_file(
        &self,
        channel_id: &str,
        payload: Value,
        filename: &str,
        bytes: &[u8],
    ) -> Result<PostedMessage, BridgeError> {
        let v = self
            .request_multipart(
                &format!("/channels/{channel_id}/messages"),
                payload,
                filename,
                bytes,
            )
            .await?;
        let id = v["id"].as_str().unwrap_or_default().to_string();
        if id.is_empty() {
            return Err(BridgeError::Discord(
                "post_message_with_file: response carried no id".into(),
            ));
        }
        Ok(PostedMessage { id })
    }

    async fn create_thread(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
    ) -> Result<String, BridgeError> {
        // type 11 = public thread (the round-2 visibility pick).
        let v = self
            .request(
                reqwest::Method::POST,
                &format!("/channels/{channel_id}/messages/{message_id}/threads"),
                Some(json!({ "name": name, "type": 11, "auto_archive_duration": 10080 })),
            )
            .await?;
        let id = v["id"].as_str().unwrap_or_default().to_string();
        if id.is_empty() {
            return Err(BridgeError::Discord(
                "create_thread: response carried no id".into(),
            ));
        }
        Ok(id)
    }

    async fn edit_message_components(
        &self,
        channel_id: &str,
        message_id: &str,
        components: Value,
    ) -> Result<(), BridgeError> {
        self.request(
            reqwest::Method::PATCH,
            &format!("/channels/{channel_id}/messages/{message_id}"),
            Some(json!({ "components": components })),
        )
        .await?;
        Ok(())
    }

    async fn respond_interaction(
        &self,
        interaction_id: &str,
        interaction_token: &str,
        mut data: Value,
    ) -> Result<(), BridgeError> {
        // Every interaction answer is ephemeral (flag 64): a command or
        // board answer is private to the invoker by design (14A).
        data["flags"] = json!(64);
        if let Some(Value::String(c)) = data.get_mut("content") {
            let t = truncate(c, 2000);
            *c = t;
        }
        self.request(
            reqwest::Method::POST,
            &format!("/interactions/{interaction_id}/{interaction_token}/callback"),
            Some(json!({ "type": 4, "data": data })),
        )
        .await?;
        Ok(())
    }
}

impl RestClient {
    /// The bot application's id (same as the bot user id for bot apps):
    /// the prefix of every command-registration path.
    pub async fn application_id(&self) -> Result<String, BridgeError> {
        let v = self
            .request(reqwest::Method::GET, "/users/@me", None)
            .await?;
        let id = v["id"].as_str().unwrap_or_default().to_string();
        if id.is_empty() {
            return Err(BridgeError::Discord(
                "users/@me: response carried no id".into(),
            ));
        }
        Ok(id)
    }

    /// Guild-scoped command registration (14A v2): guild commands are
    /// visible immediately (global ones can take an hour) and stay inside
    /// the one guild the bridge serves.
    pub async fn register_guild_commands(
        &self,
        app_id: &str,
        guild_id: &str,
        commands: Value,
    ) -> Result<(), BridgeError> {
        self.request(
            reqwest::Method::PUT,
            &format!("/applications/{app_id}/guilds/{guild_id}/commands"),
            Some(commands),
        )
        .await?;
        Ok(())
    }

    /// Empty the GLOBAL command list. The bot app predates the bridge —
    /// an earlier registration left Hermes-era commands there, and global
    /// commands show beside guild-scoped ones in every picker. The bridge
    /// is the app's only owner, so it clears the list at boot; guild
    /// registrations are untouched by this call.
    pub async fn clear_global_commands(&self, app_id: &str) -> Result<(), BridgeError> {
        self.request(
            reqwest::Method::PUT,
            &format!("/applications/{app_id}/commands"),
            Some(json!([])),
        )
        .await?;
        Ok(())
    }
}

/// GET `/gateway/bot` — the gateway entry point + session limits. Used by
/// the gateway loop for (re)connects; kept on the REST client so the
/// token handling lives in exactly one place.
pub async fn gateway_url(token: &str) -> Result<String, BridgeError> {
    let client = RestClient::new(token.to_string())?;
    let v = client
        .request(reqwest::Method::GET, "/gateway/bot", None)
        .await?;
    let url = v["url"].as_str().unwrap_or_default().to_string();
    if url.is_empty() {
        return Err(BridgeError::Discord(
            "gateway/bot: response carried no url".into(),
        ));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_scheme_not_bearer() {
        // Regression (live smoke 2026-12-12): reqwest bearer_auth sent
        // `Bearer` and Discord 401'd every call; fakes never saw it.
        assert_eq!(authorization_value("tok123"), "Bot tok123");
    }
}
