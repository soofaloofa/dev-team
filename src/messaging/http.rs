//! Minimal HTTP/1.1 server for inbound webhooks (webhook, Slack Events API, Telegram webhook).
//!
//! One request per connection (`Connection: close`), bounded header and body sizes, a read
//! deadline, and a tiny router. Deliberately small: the gateway HTTP/SSE API lives elsewhere; this
//! only carries messaging ingress.
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const MAX_HEADER_BYTES: usize = 32 * 1024;
pub const DEFAULT_MAX_BODY: usize = 1024 * 1024;
const READ_DEADLINE: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    /// Header names lowercased.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub peer: String,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(|s| s.as_str())
    }
    pub fn body_str(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap_or("")
    }
    pub fn bearer(&self) -> Option<&str> {
        let h = self.header("authorization")?;
        let (scheme, tok) = h.split_once(' ')?;
        if scheme.eq_ignore_ascii_case("bearer") {
            Some(tok.trim())
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json(status: u16, v: &Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: serde_json::to_vec(v).unwrap_or_default(),
        }
    }
    pub fn text(status: u16, t: &str) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "text/plain; charset=utf-8".into())],
            body: t.as_bytes().to_vec(),
        }
    }
    pub fn empty(status: u16) -> Self {
        Self {
            status,
            headers: vec![],
            body: vec![],
        }
    }
    pub fn with_header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

#[async_trait]
pub trait Handler: Send + Sync {
    async fn handle(&self, req: Request) -> Response;
}

/// Exact-path router. Unknown path -> 404, known path with another method -> 405.
#[derive(Default)]
pub struct Router {
    routes: Vec<(String, String, Arc<dyn Handler>)>,
}

impl Router {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn route(mut self, method: &str, path: &str, h: Arc<dyn Handler>) -> Self {
        self.routes
            .push((method.to_ascii_uppercase(), path.to_string(), h));
        self
    }
}

#[async_trait]
impl Handler for Router {
    async fn handle(&self, req: Request) -> Response {
        let mut path_seen = false;
        for (m, p, h) in &self.routes {
            if *p == req.path {
                path_seen = true;
                if *m == req.method {
                    return h.handle(req).await;
                }
            }
        }
        if path_seen {
            Response::json(405, &serde_json::json!({"error":"method_not_allowed"}))
        } else {
            Response::json(404, &serde_json::json!({"error":"not_found"}))
        }
    }
}

/// Percent-decoded `k=v&k2=v2` pairs (query strings and form bodies).
pub fn parse_form(s: &str) -> Vec<(String, String)> {
    match reqwest::Url::parse(&format!("http://x/?{s}")) {
        Ok(u) => u
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect(),
        Err(_) => vec![],
    }
}

/// Outcome of reading one request off a socket.
enum Read {
    Ok(Request),
    Err(Response),
}

async fn read_request(stream: &mut TcpStream, max_body: usize, peer: String) -> Read {
    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = find_subslice(&buf, b"\r\n\r\n") {
            break p;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Read::Err(Response::text(413, "headers too large"));
        }
        match stream.read(&mut tmp).await {
            Ok(0) => return Read::Err(Response::text(400, "incomplete request")),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => return Read::Err(Response::text(400, "read error")),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split(' ');
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts.next().unwrap_or("/");
    if method.is_empty() || !parts.next().unwrap_or("").starts_with("HTTP/1") {
        return Read::Err(Response::text(400, "bad request line"));
    }
    let mut headers = HashMap::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let (path, qs) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q),
        None => (target.to_string(), ""),
    };
    let query: HashMap<String, String> = parse_form(qs).into_iter().collect();
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
    {
        return Read::Err(Response::text(400, "chunked bodies are not supported"));
    }
    let len: usize = match headers.get("content-length") {
        Some(v) => match v.parse() {
            Ok(n) => n,
            Err(_) => return Read::Err(Response::text(400, "bad content-length")),
        },
        None => 0,
    };
    if len > max_body {
        return Read::Err(Response::text(413, "body too large"));
    }
    let mut body: Vec<u8> = buf[head_end + 4..].to_vec();
    while body.len() < len {
        match stream.read(&mut tmp).await {
            Ok(0) => return Read::Err(Response::text(400, "incomplete body")),
            Ok(n) => body.extend_from_slice(&tmp[..n]),
            Err(_) => return Read::Err(Response::text(400, "read error")),
        }
    }
    body.truncate(len);
    Read::Ok(Request {
        method,
        path,
        query,
        headers,
        body,
        peer,
    })
}

fn find_subslice(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

async fn write_response(stream: &mut TcpStream, r: &Response) {
    let mut out = format!("HTTP/1.1 {} {}\r\n", r.status, reason(r.status));
    for (k, v) in &r.headers {
        // Never let a header value split the response.
        let v: String = v.chars().filter(|c| *c != '\r' && *c != '\n').collect();
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        r.body.len()
    ));
    let _ = stream.write_all(out.as_bytes()).await;
    let _ = stream.write_all(&r.body).await;
    let _ = stream.shutdown().await;
}

/// Accept loop. Returns when `stop` flips to true.
pub async fn serve(
    listener: TcpListener,
    handler: Arc<dyn Handler>,
    max_body: usize,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = stop.changed() => { if *stop.borrow() { return; } }
            acc = listener.accept() => {
                let Ok((mut stream, addr)) = acc else { continue };
                let h = handler.clone();
                tokio::spawn(async move {
                    let peer = addr.ip().to_string();
                    let read = tokio::time::timeout(READ_DEADLINE, read_request(&mut stream, max_body, peer)).await;
                    let resp = match read {
                        Err(_) => Response::text(408, "request timeout"),
                        Ok(Read::Err(r)) => r,
                        Ok(Read::Ok(req)) => h.handle(req).await,
                    };
                    write_response(&mut stream, &resp).await;
                });
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    struct Echo;
    #[async_trait]
    impl Handler for Echo {
        async fn handle(&self, req: Request) -> Response {
            Response::json(
                200,
                &serde_json::json!({"m": req.method, "p": req.path, "q": req.query, "b": req.body_str()}),
            )
        }
    }

    /// Raw one-shot client for tests: returns (status, body).
    pub async fn raw(addr: std::net::SocketAddr, req: &str) -> (u16, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        let text = String::from_utf8_lossy(&out).into_owned();
        let status = text.split(' ').nth(1).unwrap_or("0").parse().unwrap_or(0);
        let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
        (status, body)
    }

    pub async fn start(
        h: Arc<dyn Handler>,
    ) -> (std::net::SocketAddr, tokio::sync::watch::Sender<bool>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = tokio::sync::watch::channel(false);
        tokio::spawn(serve(l, h, 65536, rx));
        (addr, tx)
    }

    #[tokio::test]
    async fn routes_and_parses() {
        let r = Router::new().route("POST", "/x", Arc::new(Echo));
        let (addr, _stop) = start(Arc::new(r)).await;
        let (st, body) = raw(
            addr,
            "POST /x?a=1&b=h%20i HTTP/1.1\r\nHost: l\r\nContent-Length: 3\r\n\r\nabc",
        )
        .await;
        assert_eq!(st, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["b"], "abc");
        assert_eq!(v["q"]["b"], "h i");
        let (st, _) = raw(addr, "GET /x HTTP/1.1\r\n\r\n").await;
        assert_eq!(st, 405);
        let (st, _) = raw(addr, "GET /nope HTTP/1.1\r\n\r\n").await;
        assert_eq!(st, 404);
    }

    #[tokio::test]
    async fn rejects_oversize_and_chunked() {
        let (addr, _stop) =
            start(Arc::new(Router::new().route("POST", "/x", Arc::new(Echo)))).await;
        let (st, _) = raw(addr, "POST /x HTTP/1.1\r\nContent-Length: 999999\r\n\r\n").await;
        assert_eq!(st, 413);
        let (st, _) = raw(
            addr,
            "POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
        )
        .await;
        assert_eq!(st, 400);
    }

    #[test]
    fn bearer_and_form() {
        let mut r = Request::default();
        r.headers
            .insert("authorization".into(), "Bearer abc".into());
        assert_eq!(r.bearer(), Some("abc"));
        assert_eq!(
            parse_form("payload=%7B%22a%22%3A1%7D&x=y+z"),
            vec![
                ("payload".into(), "{\"a\":1}".into()),
                ("x".into(), "y z".into())
            ]
        );
    }
}
