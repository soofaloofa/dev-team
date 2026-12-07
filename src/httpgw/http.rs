//! Minimal HTTP/1.1 server plumbing over tokio TCP: request parsing and response writing
//! (plain bodies and server-sent-event streams). One request per connection (`Connection: close`).
use anyhow::{anyhow, bail, Result};
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

pub const MAX_HEADER_BYTES: usize = 64 * 1024;
pub const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Whole-install archives (`/api/portability/*`) may be far larger than a JSON body.
pub const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub method: String,
    /// Percent-decoded path without the query string.
    pub path: String,
    pub query: HashMap<String, String>,
    /// Header names lower-cased.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    /// Address of the connected TCP peer (set by the server loop).
    pub peer: Option<std::net::IpAddr>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(|s| s.as_str())
    }
    pub fn cookie(&self, name: &str) -> Option<String> {
        let raw = self.header("cookie")?;
        raw.split(';').find_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == name).then(|| v.to_string())
        })
    }
    pub fn json(&self) -> Result<serde_json::Value> {
        if self.body.is_empty() {
            return Ok(serde_json::json!({}));
        }
        serde_json::from_slice(&self.body).map_err(|e| anyhow!("invalid JSON body: {e}"))
    }
    pub fn wants_sse(&self) -> bool {
        self.header("accept")
            .map(|a| a.contains("text/event-stream"))
            .unwrap_or(false)
    }
}

pub enum Body {
    Bytes(Vec<u8>),
    /// Server-sent events: each item is a complete, already-framed SSE chunk.
    Sse(mpsc::Receiver<String>),
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

impl Response {
    pub fn bytes(status: u16, ctype: &str, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), ctype.into())],
            body: Body::Bytes(body),
        }
    }
    pub fn json(status: u16, v: &serde_json::Value) -> Self {
        Self::bytes(
            status,
            "application/json",
            serde_json::to_vec(v).unwrap_or_default(),
        )
    }
    pub fn html(body: &str) -> Self {
        Self::bytes(200, "text/html; charset=utf-8", body.as_bytes().to_vec())
    }
    pub fn error(status: u16, code: &str, msg: &str) -> Self {
        Self::json(
            status,
            &serde_json::json!({"error": {"code": code, "message": msg}}),
        )
    }
    pub fn sse(rx: mpsc::Receiver<String>) -> Self {
        Self {
            status: 200,
            headers: vec![
                ("Content-Type".into(), "text/event-stream".into()),
                ("Cache-Control".into(), "no-cache".into()),
                ("X-Accel-Buffering".into(), "no".into()),
            ],
            body: Body::Sse(rx),
        }
    }
    pub fn with_header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
}

/// Frame one SSE event.
pub fn sse_frame(event: &str, data: &serde_json::Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "OK",
    }
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                match h {
                    Some(v) => {
                        out.push(v);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(p), String::new()),
        })
        .collect()
}

/// Parse a head block (request line + headers, no trailing blank line).
pub fn parse_head(head: &str) -> Result<Request> {
    let mut lines = head.split("\r\n");
    let line = lines.next().ok_or_else(|| anyhow!("empty request"))?;
    let mut parts = line.split(' ');
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts
        .next()
        .ok_or_else(|| anyhow!("malformed request line"))?;
    let version = parts.next().unwrap_or("");
    if method.is_empty() || !version.starts_with("HTTP/1.") {
        bail!("malformed request line");
    }
    let (raw_path, raw_q) = target.split_once('?').unwrap_or((target, ""));
    if !raw_path.starts_with('/') {
        bail!("request target must be origin-form");
    }
    let mut headers = HashMap::new();
    for l in lines {
        if l.is_empty() {
            continue;
        }
        let (k, v) = l
            .split_once(':')
            .ok_or_else(|| anyhow!("malformed header"))?;
        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }
    Ok(Request {
        method,
        path: percent_decode(raw_path),
        query: parse_query(raw_q),
        headers,
        body: vec![],
        peer: None,
    })
}

pub enum ReadError {
    /// Respond with this status and message, then close.
    Reject(u16, String),
    Closed,
}

pub async fn read_request<R: AsyncReadExt + Unpin>(
    r: &mut R,
    large_ok: impl Fn(&Request) -> bool,
) -> std::result::Result<Request, ReadError> {
    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(ReadError::Reject(431, "headers too large".into()));
        }
        let n = r.read(&mut chunk).await.map_err(|_| ReadError::Closed)?;
        if n == 0 {
            return Err(ReadError::Closed);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut req = parse_head(&head).map_err(|e| ReadError::Reject(400, e.to_string()))?;
    if req
        .header("transfer-encoding")
        .map(|t| !t.eq_ignore_ascii_case("identity"))
        .unwrap_or(false)
    {
        return Err(ReadError::Reject(
            501,
            "chunked request bodies are not supported".into(),
        ));
    }
    let len: usize = match req.header("content-length") {
        None => 0,
        Some(v) => v
            .parse()
            .map_err(|_| ReadError::Reject(400, "bad content-length".into()))?,
    };
    // The archive cap applies only to an already-authenticated caller (checked on the head alone).
    let cap = if req.path.starts_with("/api/portability/") && large_ok(&req) {
        MAX_ARCHIVE_BYTES
    } else {
        MAX_BODY_BYTES
    };
    if len > cap {
        return Err(ReadError::Reject(413, "body too large".into()));
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = r.read(&mut chunk).await.map_err(|_| ReadError::Closed)?;
        if n == 0 {
            return Err(ReadError::Closed);
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    req.body = body;
    Ok(req)
}

pub async fn write_response<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    resp: Response,
    head_only: bool,
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason(resp.status));
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("Connection: close\r\nX-Content-Type-Options: nosniff\r\n");
    match resp.body {
        Body::Bytes(b) => {
            head.push_str(&format!("Content-Length: {}\r\n\r\n", b.len()));
            w.write_all(head.as_bytes()).await?;
            if !head_only {
                w.write_all(&b).await?;
            }
            w.flush().await
        }
        Body::Sse(mut rx) => {
            head.push_str("\r\n");
            w.write_all(head.as_bytes()).await?;
            w.flush().await?;
            if head_only {
                return Ok(());
            }
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv()).await {
                    Ok(Some(frame)) => {
                        w.write_all(frame.as_bytes()).await?;
                        w.flush().await?;
                    }
                    Ok(None) => return Ok(()),
                    Err(_) => {
                        w.write_all(b": keepalive\n\n").await?;
                        w.flush().await?;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode() {
        assert_eq!(percent_decode("a%20b+c%2Fd"), "a b c/d");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    #[test]
    fn head_parsing() {
        let r = parse_head(
            "GET /api/x%20y?token=a%2Bb&z HTTP/1.1\r\nHost: localhost\r\nCookie: a=1; dt=2",
        )
        .unwrap();
        assert_eq!(r.method, "GET");
        assert_eq!(r.path, "/api/x y");
        assert_eq!(r.query["token"], "a+b");
        assert_eq!(r.query["z"], "");
        assert_eq!(r.cookie("dt").as_deref(), Some("2"));
        assert!(parse_head("garbage").is_err());
        assert!(parse_head("GET http://x/ HTTP/1.1").is_err());
    }

    #[tokio::test]
    async fn archive_cap_needs_authorized_head() {
        let head = format!(
            "POST /api/portability/import HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let mut r = head.as_bytes();
        let e = read_request(&mut r, |_| false).await.unwrap_err();
        assert!(matches!(e, ReadError::Reject(413, _)));
        // Authorized: the large cap applies, so the head passes the size check (body then ends).
        let mut r = head.as_bytes();
        let e = read_request(&mut r, |_| true).await.unwrap_err();
        assert!(matches!(e, ReadError::Closed));
    }
}
