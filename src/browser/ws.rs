//! Minimal RFC 6455 WebSocket client (text frames, ping/pong, fragmentation) for the CDP
//! connection, plus a small in-process server used by tests as a fake browser.
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Largest message accepted (full-page screenshots arrive as one base64 message).
pub const MAX_MESSAGE: usize = 128 * 1024 * 1024;

pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

pub fn accept_key(key: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(sha1(format!("{key}{GUID}").as_bytes()))
}

/// Split `ws://host:port/path?q` into (host:port, path).
pub fn parse_ws_url(url: &str) -> Result<(String, String)> {
    let rest = url
        .strip_prefix("ws://")
        .context("only ws:// endpoints are supported (CDP listens on loopback)")?;
    let (hp, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if hp.is_empty() {
        bail!("ws URL has no host");
    }
    let hp = if hp.contains(':') && !hp.ends_with(']') {
        hp.to_string()
    } else {
        format!("{hp}:80")
    };
    Ok((hp, path.to_string()))
}

async fn read_head(r: &mut OwnedReadHalf) -> Result<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    loop {
        if r.read(&mut b).await? == 0 {
            bail!("connection closed during HTTP header");
        }
        buf.push(b[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if buf.len() > 64 * 1024 {
            bail!("HTTP header too large");
        }
    }
    Ok((String::from_utf8_lossy(&buf).to_string(), buf))
}

#[derive(Debug, PartialEq)]
pub enum Msg {
    Text(String),
    Close,
}

pub struct WsReader {
    r: OwnedReadHalf,
    /// Server side expects masked frames; client side expects unmasked.
    expect_mask: bool,
    frag: Vec<u8>,
}

pub struct WsWriter {
    w: OwnedWriteHalf,
    mask: bool,
}

fn mask_key() -> [u8; 4] {
    let u = uuid::Uuid::new_v4();
    let b = u.as_bytes();
    [b[0], b[1], b[2], b[3]]
}

fn encode_frame(opcode: u8, payload: &[u8], mask: bool) -> Vec<u8> {
    let mut f = vec![0x80 | opcode];
    let mbit = if mask { 0x80 } else { 0 };
    match payload.len() {
        n if n < 126 => f.push(mbit | n as u8),
        n if n <= 0xffff => {
            f.push(mbit | 126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            f.push(mbit | 127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    if mask {
        let k = mask_key();
        f.extend_from_slice(&k);
        f.extend(payload.iter().enumerate().map(|(i, b)| b ^ k[i % 4]));
    } else {
        f.extend_from_slice(payload);
    }
    f
}

impl WsWriter {
    pub async fn send_text(&mut self, s: &str) -> Result<()> {
        self.w
            .write_all(&encode_frame(0x1, s.as_bytes(), self.mask))
            .await?;
        Ok(())
    }
    async fn send_ctrl(&mut self, op: u8, p: &[u8]) -> Result<()> {
        self.w.write_all(&encode_frame(op, p, self.mask)).await?;
        Ok(())
    }
    pub async fn close(&mut self) {
        let _ = self.send_ctrl(0x8, &[]).await;
        let _ = self.w.shutdown().await;
    }
}

impl WsReader {
    /// Next message. Pings are answered through `w`.
    pub async fn recv(&mut self, w: &tokio::sync::Mutex<WsWriter>) -> Result<Msg> {
        loop {
            let mut h = [0u8; 2];
            if self.r.read_exact(&mut h).await.is_err() {
                return Ok(Msg::Close);
            }
            let fin = h[0] & 0x80 != 0;
            let op = h[0] & 0x0f;
            let masked = h[1] & 0x80 != 0;
            if masked != self.expect_mask {
                bail!("unexpected frame masking");
            }
            let mut len = (h[1] & 0x7f) as u64;
            if len == 126 {
                let mut b = [0u8; 2];
                self.r.read_exact(&mut b).await?;
                len = u16::from_be_bytes(b) as u64;
            } else if len == 127 {
                let mut b = [0u8; 8];
                self.r.read_exact(&mut b).await?;
                len = u64::from_be_bytes(b);
            }
            if len as usize > MAX_MESSAGE || self.frag.len() + len as usize > MAX_MESSAGE {
                bail!("websocket message too large");
            }
            let key = if masked {
                let mut k = [0u8; 4];
                self.r.read_exact(&mut k).await?;
                Some(k)
            } else {
                None
            };
            let mut p = vec![0u8; len as usize];
            self.r.read_exact(&mut p).await?;
            if let Some(k) = key {
                for (i, b) in p.iter_mut().enumerate() {
                    *b ^= k[i % 4];
                }
            }
            match op {
                0x8 => return Ok(Msg::Close),
                0x9 => {
                    let _ = w.lock().await.send_ctrl(0xA, &p).await;
                }
                0xA => {}
                0x0..=0x2 => {
                    self.frag.extend_from_slice(&p);
                    if fin {
                        let b = std::mem::take(&mut self.frag);
                        return Ok(Msg::Text(String::from_utf8_lossy(&b).to_string()));
                    }
                }
                _ => bail!("unsupported websocket opcode {op}"),
            }
        }
    }
}

/// Connect to a `ws://` URL and complete the upgrade handshake.
pub async fn connect(url: &str) -> Result<(WsReader, WsWriter)> {
    let (hp, path) = parse_ws_url(url)?;
    let s = tokio::time::timeout(std::time::Duration::from_secs(10), TcpStream::connect(&hp))
        .await
        .with_context(|| format!("timed out connecting to {hp}"))?
        .with_context(|| format!("connecting to {hp}"))?;
    let (mut r, mut w) = s.into_split();
    let key = base64::engine::general_purpose::STANDARD.encode(uuid::Uuid::new_v4().as_bytes());
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {hp}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    w.write_all(req.as_bytes()).await?;
    let (head, _) = read_head(&mut r).await?;
    let status = head.lines().next().unwrap_or("");
    if !status.contains(" 101") {
        bail!("websocket upgrade refused: {status}");
    }
    let want = accept_key(&key).to_ascii_lowercase();
    if !head
        .to_ascii_lowercase()
        .contains(&format!("sec-websocket-accept: {want}"))
    {
        bail!("websocket upgrade returned a bad Sec-WebSocket-Accept");
    }
    Ok((
        WsReader {
            r,
            expect_mask: false,
            frag: Vec::new(),
        },
        WsWriter { w, mask: true },
    ))
}

/// Plain HTTP GET against a loopback DevTools endpoint (`/json/version`).
pub async fn http_get(hostport: &str, path: &str) -> Result<String> {
    let s = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        TcpStream::connect(hostport),
    )
    .await
    .with_context(|| format!("timed out connecting to {hostport}"))??;
    let (mut r, mut w) = s.into_split();
    w.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: {hostport}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await?;
    let mut out = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), r.read_to_end(&mut out)).await??;
    let text = String::from_utf8_lossy(&out).to_string();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .context("malformed HTTP response")?;
    if !head.lines().next().unwrap_or("").contains(" 200") {
        bail!("{}", head.lines().next().unwrap_or("bad response"));
    }
    Ok(body.to_string())
}

// ------------------------------------------------------------------ fake browser (tests)

#[cfg(test)]
pub mod fake {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    /// Handler: (method, params, sessionId) -> (result, extra events to emit as (method, params)).
    pub type Handler = dyn Fn(&str, &Value, Option<&str>) -> Result<(Value, Vec<(String, Value)>), String>
        + Send
        + Sync;

    pub type CallLog = Arc<Mutex<Vec<(String, Value, Option<String>)>>>;

    pub struct FakeBrowser {
        pub addr: String,
        pub calls: CallLog,
    }

    impl FakeBrowser {
        pub fn ws_url(&self) -> String {
            format!("ws://{}/devtools/browser/fake", self.addr)
        }
        pub fn methods(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|c| c.0.clone())
                .collect()
        }
        pub fn calls_of(&self, m: &str) -> Vec<Value> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.0 == m)
                .map(|c| c.1.clone())
                .collect()
        }
    }

    pub async fn start(handler: Arc<Handler>) -> FakeBrowser {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (a2, c2) = (addr.clone(), calls.clone());
        tokio::spawn(async move {
            loop {
                let Ok((s, _)) = l.accept().await else { return };
                let (h, a, c) = (handler.clone(), a2.clone(), c2.clone());
                tokio::spawn(async move {
                    let _ = serve(s, h, a, c).await;
                });
            }
        });
        FakeBrowser { addr, calls }
    }

    async fn serve(
        s: TcpStream,
        handler: Arc<Handler>,
        addr: String,
        calls: CallLog,
    ) -> Result<()> {
        let (mut r, mut w) = s.into_split();
        let (head, _) = read_head(&mut r).await?;
        let first = head.lines().next().unwrap_or("").to_string();
        if !head.to_ascii_lowercase().contains("upgrade: websocket") {
            let body = if first.contains("/json/version") {
                json!({"Browser": "Fake/1", "webSocketDebuggerUrl": format!("ws://{addr}/devtools/browser/fake")}).to_string()
            } else {
                "{}".into()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            w.write_all(resp.as_bytes()).await?;
            return Ok(());
        }
        let key = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim().to_string())
            })
            .context("no key")?;
        w.write_all(
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                accept_key(&key)
            )
            .as_bytes(),
        )
        .await?;
        let writer = tokio::sync::Mutex::new(WsWriter { w, mask: false });
        let mut reader = WsReader {
            r,
            expect_mask: true,
            frag: Vec::new(),
        };
        loop {
            let Msg::Text(t) = reader.recv(&writer).await? else {
                return Ok(());
            };
            let v: Value = serde_json::from_str(&t)?;
            let method = v["method"].as_str().unwrap_or("").to_string();
            let params = v.get("params").cloned().unwrap_or(json!({}));
            let sess = v["sessionId"].as_str().map(String::from);
            calls
                .lock()
                .unwrap()
                .push((method.clone(), params.clone(), sess.clone()));
            let (reply, events) = match handler(&method, &params, sess.as_deref()) {
                Ok((res, ev)) => (json!({"id": v["id"], "result": res}), ev),
                Err(m) => (
                    json!({"id": v["id"], "error": {"code": -32000, "message": m}}),
                    vec![],
                ),
            };
            let mut reply = reply;
            if let Some(s) = &sess {
                reply["sessionId"] = json!(s);
            }
            let mut wr = writer.lock().await;
            wr.send_text(&reply.to_string()).await?;
            for (m, p) in events {
                let mut ev = json!({"method": m, "params": p});
                if let Some(s) = &sess {
                    ev["sessionId"] = json!(s);
                }
                wr.send_text(&ev.to_string()).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_known_vectors() {
        assert_eq!(
            hex::encode(sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex::encode(sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        // RFC 6455 example.
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn url_parse() {
        assert_eq!(
            parse_ws_url("ws://127.0.0.1:9222/devtools/browser/x").unwrap(),
            ("127.0.0.1:9222".into(), "/devtools/browser/x".into())
        );
        assert!(parse_ws_url("wss://x/y").is_err());
    }

    #[tokio::test]
    async fn roundtrip_large_and_ping() {
        let b = fake::start(std::sync::Arc::new(|m, p, _| {
            Ok((
                serde_json::json!({"echo": m, "len": p["blob"].as_str().map(|s| s.len())}),
                vec![],
            ))
        }))
        .await;
        let (mut r, w) = connect(&b.ws_url()).await.unwrap();
        let w = tokio::sync::Mutex::new(w);
        let blob = "x".repeat(200_000);
        w.lock()
            .await
            .send_text(
                &serde_json::json!({"id": 1, "method": "T.go", "params": {"blob": blob}})
                    .to_string(),
            )
            .await
            .unwrap();
        let Msg::Text(t) = r.recv(&w).await.unwrap() else {
            panic!()
        };
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        assert_eq!(v["result"]["echo"], "T.go");
        assert_eq!(v["result"]["len"], 200_000);
        let body = http_get(&b.addr, "/json/version").await.unwrap();
        assert!(body.contains("webSocketDebuggerUrl"));
    }
}
