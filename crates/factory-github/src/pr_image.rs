//! PR image embedding — DiscordMod AGENT.MD §9.
//!
//! §9 requires every PR body to END with a `## Screenshots` section
//! embedding at least one image, always. On a private repo there is exactly
//! one form that renders: the asset is committed on the PR branch under
//! `pr-assets/<concern>/<name>`, hosted as a SECRET gist (`POST /gists`,
//! `public: false`), and embedded via the per-file raw URL with the
//! commit-stable revision hash pinned, plus the repo blob view at the head
//! SHA as a fallback link. PNG bytes are wrapped as a data-URI SVG (an
//! `<svg>` whose single `<image>` child carries the base64 PNG in a
//! `data:image/png` href); SVG assets are gisted directly (an SVG gist
//! renders identically — verified via the PR 23 diagram — and the runner
//! image has no SVG-to-PNG rasterizer, so diagrams are SVG while screenshots
//! may be PNG). The repo's own `raw.githubusercontent.com` URL never renders
//! (the auth-less GitHub image proxy cannot fetch it on a private repo) —
//! `.github/workflows/pr-images.yml` hard-fails that shape, and so does
//! [`gist_pinned_raw_url`].
//!
//! Gist token ladder ([`resolve_gist_token`]): env
//! `GITHUB_PERSONAL_ACCESS_TOKEN` override wins; else the file at env
//! `FACTORY_MCP_JSON` (default `/home/factory/.omp/agent/mcp.json` — the
//! compose.yaml path-identical mount) is parsed by RECURSIVE key search, so
//! the file shape is never assumed (`mcpServers.<name>.env.<KEY>` or
//! top-level). Error strings name the missing source, never the value: the
//! token rides only inside the octocrab client's memory for the POST —
//! never an out line, event, store row, error string, or `.git/config`.

use std::path::{Path, PathBuf};

use base64::Engine;
use serde_json::Value;

use crate::{api_err, GhError};

/// One committed PR image asset: its repo-relative path (the blob-view
/// fallback link keeps it verbatim) and the raw bytes.
pub struct PrImageAsset {
    pub repo_path: String,
    pub bytes: Vec<u8>,
}

/// The gist-hosting seam: the drive injects [`OctoGist`], tests inject a
/// mock — no network in `cargo test`.
pub trait GistClient {
    /// `POST /gists`, `public: false`, exactly one file; returns the pinned
    /// raw URL of that file (see [`gist_pinned_raw_url`]).
    fn create_secret_gist(&self, filename: &str, content: &str) -> Result<String, GhError>;
}

/// Real gist client. Same hidden-runtime pattern as
/// [`crate::GitHub::create_pr`]: a private tokio runtime around the async
/// octocrab call, built per call so nothing async outlives it.
pub struct OctoGist {
    token: String,
}

impl OctoGist {
    pub fn new(token: String) -> Self {
        Self { token }
    }

    async fn create_secret_gist_async(
        &self,
        filename: &str,
        content: &str,
    ) -> Result<String, GhError> {
        let octo = octocrab::Octocrab::builder()
            .personal_token(self.token.clone())
            .build()
            .map_err(|e| GhError::Api(api_err(e)))?;
        let resp: Value = octo
            .post("/gists", Some(&gist_payload(filename, content)))
            .await
            .map_err(|e| GhError::Api(api_err(e)))?;
        gist_pinned_raw_url(&resp, filename)
    }
}

impl GistClient for OctoGist {
    fn create_secret_gist(&self, filename: &str, content: &str) -> Result<String, GhError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|e| GhError::Api(format!("tokio runtime: {e}")))?;
        runtime.block_on(self.create_secret_gist_async(filename, content))
    }
}

/// Wrap PNG bytes as a data-URI SVG: an `<svg>` element whose single
/// `<image>` child carries the base64 PNG in a `data:image/png` href (both
/// `href` and `xlink:href` — renderers differ). Validates the PNG magic and
/// the IHDR width/height (big-endian u32 at offsets 16/20) so a misnamed or
/// truncated file fails here instead of rendering broken on GitHub.
pub fn png_to_data_uri_svg(png: &[u8]) -> Result<String, GhError> {
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if png.len() < 24 || png[..8] != PNG_MAGIC || &png[12..16] != b"IHDR" {
        return Err(GhError::Api(
            "pr image: not a PNG (bad magic or truncated IHDR) — §9 needs a real image".into(),
        ));
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    if width == 0 || height == 0 {
        return Err(GhError::Api(format!(
            "pr image: PNG IHDR declares a zero dimension ({width}x{height}) — nothing would render"
        )));
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(png);
    let data_uri = format!("data:image/png;base64,{b64}");
    Ok(format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{width}" height="{height}" viewBox="0 0 {width} {height}"><image width="{width}" height="{height}" href="{data_uri}" xlink:href="{data_uri}"/></svg>"#
    ))
}

/// The `POST /gists` payload: exactly one file, `public: false` — a secret
/// gist is the only hosting form that renders in a private-repo PR body
/// (DiscordMod AGENT.MD §9).
pub fn gist_payload(filename: &str, content: &str) -> Value {
    serde_json::json!({
        "description": "factory PR image (DiscordMod AGENT.MD §9)",
        "public": false,
        "files": { filename: { "content": content } },
    })
}

/// Extract the per-file raw URL with the commit-stable revision hash pinned
/// from a create-gist response. Both plausible API shapes are handled (the
/// live dry-run pins which one GitHub actually answers):
/// * `files[filename].raw_url` when present AND containing `/raw/` — used
///   as-is;
/// * else the constructed pinned form
///   `https://gist.githubusercontent.com/{owner.login}/{id}/raw/{history[0].version}/{filename}`
///   (`history[0].version` is the gist's revision sha).
///
/// Any candidate containing `raw.githubusercontent.com` is rejected — the
/// auth-less image proxy cannot fetch it on a private repo (§9's hard rule;
/// the constructed gist URL contains neither banned substring).
pub fn gist_pinned_raw_url(resp: &Value, filename: &str) -> Result<String, GhError> {
    if let Some(url) = resp
        .get("files")
        .and_then(|files| files.get(filename))
        .and_then(|file| file.get("raw_url"))
        .and_then(Value::as_str)
    {
        if url.contains("/raw/") {
            return reject_raw_githubusercontent(url);
        }
    }
    let login = resp
        .get("owner")
        .and_then(|owner| owner.get("login"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            GhError::Api(
                "pr image: gist response has no owner.login — cannot pin the raw URL".into(),
            )
        })?;
    let id = match resp.get("id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => {
            return Err(GhError::Api(
                "pr image: gist response has no id — cannot pin the raw URL".into(),
            ))
        }
    };
    let version = resp
        .get("history")
        .and_then(Value::as_array)
        .and_then(|history| history.first())
        .and_then(|entry| entry.get("version"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            GhError::Api(
                "pr image: gist response has no history[0].version — cannot pin the raw URL".into(),
            )
        })?;
    reject_raw_githubusercontent(&format!(
        "https://gist.githubusercontent.com/{login}/{id}/raw/{version}/{filename}"
    ))
}

/// §9's hard rule: the repo-raw host never renders in a private-repo PR
/// body (the auth-less GitHub image proxy cannot fetch it).
fn reject_raw_githubusercontent(url: &str) -> Result<String, GhError> {
    if url.contains("raw.githubusercontent.com") {
        return Err(GhError::Api(format!(
            "pr image: gist raw URL {url} is raw.githubusercontent.com — §9 bans it (the auth-less image proxy cannot fetch it on a private repo)"
        )));
    }
    Ok(url.to_string())
}

/// Host one committed asset as a secret gist and return its pinned raw URL.
/// Dispatch by extension: `.svg` passes through as-is (an SVG gist renders
/// identically — verified via the PR 23 diagram — and the runner image has
/// no SVG-to-PNG rasterizer, so diagrams are SVG); `.png` is wrapped as a
/// data-URI SVG ([`png_to_data_uri_svg`]); anything else is an honest error.
/// The gist filename is the asset basename with the extension forced to
/// `.svg` — the gist API serves by extension and both hosting paths produce
/// SVG content (the verified anonymous fetch answered `image/svg+xml`).
///
/// Orphaned-gist note (plan decision 9): a crash between this POST and the
/// `create_pr` call leaves one secret, tiny gist behind on replay (which
/// creates a second); no cleanup path exists and none is wanted — the gist
/// is unlisted and the PR is its only consumer.
pub fn host_pr_image(client: &dyn GistClient, asset: &PrImageAsset) -> Result<String, GhError> {
    let path = Path::new(&asset.repo_path);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| GhError::Api(format!("pr image {}: unusable filename", asset.repo_path)))?;
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .unwrap_or_default();
    let content = match ext.as_str() {
        "svg" => String::from_utf8(asset.bytes.clone()).map_err(|e| {
            GhError::Api(format!(
                "pr image {}: SVG asset is not valid UTF-8: {e}",
                asset.repo_path
            ))
        })?,
        "png" => png_to_data_uri_svg(&asset.bytes)?,
        other => {
            return Err(GhError::Api(format!(
                "pr image {}: unsupported extension .{other} — §9 accepts .svg diagrams and .png screenshots",
                asset.repo_path
            )))
        }
    };
    client.create_secret_gist(&format!("{stem}.svg"), &content)
}

/// The `## Screenshots` section body (§9): the gist raw-URL embed plus the
/// repo blob view at the head SHA as a fallback link. The blob URL is a
/// LINK, not an image, so the CI shape rules never touch it.
pub fn screenshots_section(gist_raw_url: &str, blob_url: &str) -> String {
    format!("![factory-task]({gist_raw_url})\n\n[pr-assets blob view]({blob_url})")
}

/// The gist token ladder (plan decision 3): env `GITHUB_PERSONAL_ACCESS_TOKEN`
/// override wins; else the file at env `FACTORY_MCP_JSON` (default
/// `/home/factory/.omp/agent/mcp.json` — the compose.yaml path-identical
/// mount target, same absolute-path precedent as the omp config mounts) is
/// read and searched recursively for the `GITHUB_PERSONAL_ACCESS_TOKEN` key.
/// Error strings name the missing source, never the value. An absent mount
/// source fails loudly here (docker would have fabricated a directory at the
/// mount target), which the drive rides as a bounded infra fault — never a
/// silent skip.
pub fn resolve_gist_token() -> Result<String, GhError> {
    let mcp_path = std::env::var("FACTORY_MCP_JSON")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/home/factory/.omp/agent/mcp.json"));
    resolve_gist_token_from(
        std::env::var("GITHUB_PERSONAL_ACCESS_TOKEN").ok(),
        &mcp_path,
    )
}

/// The injectable seam behind [`resolve_gist_token`]: tests drive both
/// branches without touching the process env or the host file.
pub fn resolve_gist_token_from(
    env_value: Option<String>,
    mcp_path: &Path,
) -> Result<String, GhError> {
    if let Some(value) = env_value {
        let value = value.trim();
        if !value.is_empty() {
            return Ok(value.to_string());
        }
    }
    let text = std::fs::read_to_string(mcp_path).map_err(|e| {
        GhError::Io(format!(
            "gist token: cannot read {}: {e} — set GITHUB_PERSONAL_ACCESS_TOKEN or mount the mcp.json (DiscordMod AGENT.MD §9)",
            mcp_path.display()
        ))
    })?;
    let parsed: Value = serde_json::from_str(&text).map_err(|e| {
        GhError::Api(format!(
            "gist token: {} is not valid JSON: {e}",
            mcp_path.display()
        ))
    })?;
    find_first_string(&parsed, "GITHUB_PERSONAL_ACCESS_TOKEN").ok_or_else(|| {
        GhError::Api(format!(
            "gist token: no GITHUB_PERSONAL_ACCESS_TOKEN key in {}",
            mcp_path.display()
        ))
    })
}

/// Depth-first search for the first non-empty string value under `key`, at
/// ANY depth — the mcp.json shape is not assumed (the host file is not
/// visible from the checkout). serde_json objects are BTreeMaps (no
/// `preserve_order` feature in this workspace), so the traversal is
/// deterministic across runs.
fn find_first_string(value: &Value, key: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(s)) = map.get(key) {
                let s = s.trim();
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
            map.values().find_map(|v| find_first_string(v, key))
        }
        Value::Array(items) => items.iter().find_map(|v| find_first_string(v, key)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Synthetic PNG: real magic + IHDR marker + the requested dimensions.
    /// The wrapper only reads the header, so the payload bytes are filler.
    fn synthetic_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = Vec::new();
        png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        png.extend_from_slice(&13u32.to_be_bytes()); // IHDR data length
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png.extend_from_slice(&[0; 16]); // filler tail, past the header read
        png
    }

    /// Mock gist client: captures `(filename, content)` per call, returns a
    /// canned raw URL. No network anywhere in `cargo test`.
    struct MockGist {
        calls: RefCell<Vec<(String, String)>>,
        raw_url: String,
    }

    impl MockGist {
        fn new(raw_url: &str) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                raw_url: raw_url.to_string(),
            }
        }
    }

    impl GistClient for MockGist {
        fn create_secret_gist(&self, filename: &str, content: &str) -> Result<String, GhError> {
            self.calls
                .borrow_mut()
                .push((filename.to_string(), content.to_string()));
            Ok(self.raw_url.clone())
        }
    }

    fn temp_file(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "factory-github-primage-{tag}-{}.json",
            std::process::id()
        ))
    }

    #[test]
    fn png_wrap_is_a_data_uri_svg() {
        let png = synthetic_png(2, 3);
        let svg = png_to_data_uri_svg(&png).expect("wrap");
        assert!(svg.starts_with("<svg"), "{svg}");
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        assert!(
            svg.contains(&format!("data:image/png;base64,{expected_b64}")),
            "exact STANDARD encoding of the input: {svg}"
        );
        assert!(svg.contains(r#"width="2" height="3""#), "{svg}");
        assert!(svg.contains(r#"viewBox="0 0 2 3""#), "{svg}");
        assert_eq!(
            svg.matches("<image").count(),
            1,
            "exactly one <image> child: {svg}"
        );
        // Bad magic, truncation, and zero dimensions are errors, not
        // broken renders.
        assert!(png_to_data_uri_svg(b"not a png at all!!!!!!!!!!!").is_err());
        assert!(png_to_data_uri_svg(&png[..16]).is_err());
        assert!(png_to_data_uri_svg(&synthetic_png(0, 3)).is_err());
    }

    #[test]
    fn gist_payload_is_secret() {
        let payload = gist_payload("shot.svg", "<svg/>");
        assert_eq!(payload["public"], serde_json::json!(false));
        let files = payload["files"].as_object().expect("files object");
        assert_eq!(files.len(), 1, "exactly one file: {files:?}");
        assert_eq!(files["shot.svg"]["content"], serde_json::json!("<svg/>"));
        assert!(
            payload["description"]
                .as_str()
                .unwrap()
                .contains("AGENT.MD §9"),
            "{payload}"
        );
    }

    #[test]
    fn raw_url_extraction_pins_the_hash() {
        // (a) files[name].raw_url present and /raw/-shaped: used as-is.
        let resp = serde_json::json!({
            "files": { "x.svg": { "raw_url": "https://gist.githubusercontent.com/tester/abc/raw/rev1/x.svg" } }
        });
        assert_eq!(
            gist_pinned_raw_url(&resp, "x.svg").unwrap(),
            "https://gist.githubusercontent.com/tester/abc/raw/rev1/x.svg"
        );
        // (b) no raw_url: constructed from owner/id/history[0].version —
        // the commit-stable revision hash pinned.
        let resp = serde_json::json!({
            "owner": { "login": "tester" },
            "id": "abc123",
            "history": [ { "version": "deadbeef" } ]
        });
        assert_eq!(
            gist_pinned_raw_url(&resp, "x.svg").unwrap(),
            "https://gist.githubusercontent.com/tester/abc123/raw/deadbeef/x.svg"
        );
        // (c) a raw.githubusercontent.com candidate is rejected (§9).
        let resp = serde_json::json!({
            "files": { "x.svg": { "raw_url": "https://raw.githubusercontent.com/gist/tester/abc/raw/x.svg" } }
        });
        assert!(gist_pinned_raw_url(&resp, "x.svg").is_err());
        // (d) neither shape: honest error.
        assert!(gist_pinned_raw_url(&serde_json::json!({}), "x.svg").is_err());
    }

    #[test]
    fn host_pr_image_dispatch() {
        let raw = "https://gist.githubusercontent.com/t/a/raw/v/shot.svg";
        // .svg passes through; the gist filename keeps the stem.
        let mock = MockGist::new(raw);
        let svg_asset = PrImageAsset {
            repo_path: "pr-assets/diagram/a.svg".into(),
            bytes: b"<svg/>".to_vec(),
        };
        assert_eq!(host_pr_image(&mock, &svg_asset).unwrap(), raw);
        assert_eq!(mock.calls.borrow()[0].0, "a.svg");
        assert_eq!(mock.calls.borrow()[0].1, "<svg/>");
        // .png is wrapped; the gist filename is stem.svg, NOT .png.
        let mock = MockGist::new(raw);
        let png = synthetic_png(2, 3);
        let png_asset = PrImageAsset {
            repo_path: "pr-assets/shot/b.png".into(),
            bytes: png.clone(),
        };
        assert_eq!(host_pr_image(&mock, &png_asset).unwrap(), raw);
        assert_eq!(mock.calls.borrow()[0].0, "b.svg");
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        assert!(mock.calls.borrow()[0].1.contains(&b64));
        // .jpg is an honest error, and nothing is POSTed.
        let mock = MockGist::new(raw);
        let jpg_asset = PrImageAsset {
            repo_path: "pr-assets/shot/c.jpg".into(),
            bytes: vec![1, 2, 3],
        };
        assert!(host_pr_image(&mock, &jpg_asset).is_err());
        assert!(mock.calls.borrow().is_empty());
    }

    #[test]
    fn screenshots_section_format() {
        let section = screenshots_section(
            "https://gist.githubusercontent.com/t/a/raw/v/shot.svg",
            "https://github.com/Ajohnson-1/factory/blob/abc/pr-assets/diagram/a.svg",
        );
        assert!(section.starts_with("![factory-task](https://gist.githubusercontent.com/"));
        assert!(section.contains(
            "[pr-assets blob view](https://github.com/Ajohnson-1/factory/blob/abc/pr-assets/diagram/a.svg)"
        ));
    }

    #[test]
    fn token_resolver() {
        // Env override wins; the file is never read (a missing path proves it).
        let missing = temp_file("absent");
        assert_eq!(
            resolve_gist_token_from(Some("tok".into()), &missing).unwrap(),
            "tok"
        );
        // Nested mcp.json shape: recursive key search finds it.
        let path = temp_file("nested");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"github":{"env":{"GITHUB_PERSONAL_ACCESS_TOKEN":"ghp_fixture"}}}}"#,
        )
        .expect("write fixture");
        assert_eq!(resolve_gist_token_from(None, &path).unwrap(), "ghp_fixture");
        let _ = std::fs::remove_file(&path);
        // Missing key: error naming the source, never a token value.
        let path = temp_file("nokey");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"github":{"env":{"OTHER":"ghp_secretfixture"}}}}"#,
        )
        .expect("write fixture");
        let err = resolve_gist_token_from(None, &path).expect_err("no key");
        let msg = err.to_string();
        assert!(msg.contains("factory-github-primage-nokey"), "{msg}");
        assert!(
            !msg.contains("ghp_secretfixture"),
            "error must never carry the value: {msg}"
        );
        let _ = std::fs::remove_file(&path);
        // Unreadable source: error names the path, never a value.
        let err = resolve_gist_token_from(None, &temp_file("unreadable")).expect_err("no file");
        let msg = err.to_string();
        assert!(msg.contains("factory-github-primage-unreadable"), "{msg}");
    }
}
