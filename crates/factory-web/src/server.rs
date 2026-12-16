//! A strict hand-rolled HTTP/1.1 server over `std::net` — the plan's
//! zero-dependency choice (the repo dependency rule + the protected
//! Cargo.lock; the surface is compose-network-internal behind Caddy, which
//! handles keep-alive client-side, so the upstream close is fine).
//!
//! Discipline: thread-per-connection, `Connection: close`, Content-Length
//! bodies capped at [`MAX_BODY_BYTES`], chunked/Transfer-Encoding rejected,
//! malformed requests → 400. Every connection is independent: a malformed
//! request can never take the server down.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;

/// Content-Length bodies above this are refused (413): the API's largest
/// body is a settings/prompt save; 4 MiB is generous headroom.
pub const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_REQUEST_LINE: usize = 8 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 100;

#[derive(Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    /// Header names lowercased; values as sent.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn query_str(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(|s| s.as_str())
    }

    pub fn body_str(&self) -> Option<String> {
        String::from_utf8(self.body.clone()).ok()
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json(status: u16, value: &serde_json::Value) -> Response {
        Response {
            status,
            content_type: "application/json".to_string(),
            body: serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
        }
    }

    /// Every error body names the message verbatim (TUI voice precedent):
    /// `{"error": "<store/validation message>"}`.
    pub fn error(status: u16, message: &str) -> Response {
        Response::json(status, &serde_json::json!({ "error": message.to_string() }))
    }

    pub fn text(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Response {
        Response {
            status,
            content_type: content_type.to_string(),
            body: body.into(),
        }
    }
}

pub type Handler = Arc<dyn Fn(Request) -> Response + Send + Sync>;

/// Thread-per-connection; the listener loop never dies on a bad connection.
pub fn serve(listener: TcpListener, handler: Handler) -> std::io::Result<()> {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let handler = handler.clone();
                std::thread::spawn(move || {
                    let _ = handle(stream, handler);
                });
            }
            Err(_) => continue,
        }
    }
    Ok(())
}

fn handle(mut stream: TcpStream, handler: Handler) -> std::io::Result<()> {
    let response = match read_request(&mut stream) {
        Ok(req) => handler(req),
        Err(status) => Response::error(status, reason(status)),
    };
    write_response(&mut stream, &response)
}

pub(crate) fn reason(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    }
}

/// Percent-decode a query value (`+` = space); malformed escapes pass
/// through literally (a text search treats them as text).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_query(q: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

/// The strict request reader: anything it cannot parse exactly is a 4xx,
/// never a guess. Chunked bodies are refused outright — a silently
/// mis-read body is worse than a rejected one.
fn read_request(stream: &mut TcpStream) -> Result<Request, u16> {
    let mut reader = BufReader::new(&*stream);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).map_err(|_| 400u16)?;
    if n == 0 || request_line.len() > MAX_REQUEST_LINE {
        return Err(400);
    }
    let request_line = request_line.trim_end();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().ok_or(400u16)?;
    let version = parts.next().ok_or(400u16)?;
    if parts.next().is_some() || !target.starts_with('/') {
        return Err(400);
    }
    if !matches!(method.as_str(), "GET" | "POST" | "PUT" | "HEAD") {
        return Err(400);
    }
    if !version.starts_with("HTTP/1.") {
        return Err(400);
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (target.to_string(), BTreeMap::new()),
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut total = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400); // EOF mid-headers
        }
        total += n;
        if total > MAX_HEADER_BYTES {
            return Err(400);
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(400);
        }
        let Some((name, value)) = trimmed.split_once(':') else {
            return Err(400);
        };
        let name = name.trim().to_lowercase();
        if name.is_empty() {
            return Err(400);
        }
        headers.push((name, value.trim().to_string()));
    }
    if headers.iter().any(|(n, _)| n == "transfer-encoding") {
        return Err(400);
    }
    let content_length: usize = match headers.iter().find(|(n, _)| n == "content-length") {
        None => 0,
        Some((_, v)) => v.parse().map_err(|_| 400u16)?,
    };
    if content_length > MAX_BODY_BYTES {
        return Err(413);
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).map_err(|_| 400u16)?;
    }
    Ok(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn write_response(stream: &mut TcpStream, response: &Response) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason(response.status),
        response.content_type,
        response.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_handles_plus_and_escapes() {
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("%2Fapi%2Ftasks"), "/api/tasks");
        assert_eq!(percent_decode("%zz"), "%zz"); // literal passthrough
    }

    #[test]
    fn parse_query_splits_pairs() {
        let q = parse_query("view=terminal&repo=discordmod&q=fix%20the%20thing");
        assert_eq!(q["view"], "terminal");
        assert_eq!(q["repo"], "discordmod");
        assert_eq!(q["q"], "fix the thing");
    }
}
