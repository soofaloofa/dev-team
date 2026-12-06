//! AWS binary event-stream framing (`application/vnd.amazon.eventstream`) as used by
//! ConverseStream, plus the assembler that folds ConverseStream events into the same JSON shape
//! the non-streaming Converse call returns.
//!
//! Frame layout (big endian): total length u32, headers length u32, CRC32 of those 8 bytes,
//! headers, payload, CRC32 of everything before it.
use crate::types::{Event, EventTx};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const PRELUDE: usize = 12;
/// Reject absurd frames instead of buffering them (the service caps events far below this).
const MAX_FRAME: usize = 24 * 1024 * 1024;

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC_TABLE: [u32; 256] = crc_table();

/// IEEE CRC-32 (zlib polynomial).
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub headers: Vec<(String, String)>,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Incremental decoder: feed arbitrary byte chunks, pull complete frames.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }
    /// Bytes buffered that do not yet form a whole frame.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }
    /// The next complete frame, `Ok(None)` if more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, String> {
        if self.buf.len() < PRELUDE {
            return Ok(None);
        }
        let total = be32(&self.buf[0..4]) as usize;
        let hlen = be32(&self.buf[4..8]) as usize;
        if crc32(&self.buf[0..8]) != be32(&self.buf[8..12]) {
            return Err("event-stream prelude CRC mismatch".into());
        }
        if !(PRELUDE + 4..=MAX_FRAME).contains(&total) || hlen > total - PRELUDE - 4 {
            return Err(format!(
                "invalid event-stream lengths (total {total}, headers {hlen})"
            ));
        }
        if self.buf.len() < total {
            return Ok(None);
        }
        let msg: Vec<u8> = self.buf.drain(..total).collect();
        if crc32(&msg[..total - 4]) != be32(&msg[total - 4..]) {
            return Err("event-stream message CRC mismatch".into());
        }
        let headers = parse_headers(&msg[PRELUDE..PRELUDE + hlen])?;
        Ok(Some(Frame {
            headers,
            payload: msg[PRELUDE + hlen..total - 4].to_vec(),
        }))
    }
}

fn parse_headers(mut h: &[u8]) -> Result<Vec<(String, String)>, String> {
    let bad = || "malformed event-stream headers".to_string();
    let mut out = Vec::new();
    while !h.is_empty() {
        let nl = *h.first().ok_or_else(bad)? as usize;
        if h.len() < 1 + nl + 1 {
            return Err(bad());
        }
        let name = String::from_utf8_lossy(&h[1..1 + nl]).to_string();
        let ty = h[1 + nl];
        h = &h[2 + nl..];
        let (val, used): (String, usize) = match ty {
            0 => ("true".into(), 0),
            1 => ("false".into(), 0),
            2 => (fixed(h, 1)?, 1),
            3 => (fixed(h, 2)?, 2),
            4 => (fixed(h, 4)?, 4),
            5 | 8 => (fixed(h, 8)?, 8),
            9 => (fixed(h, 16)?, 16),
            6 | 7 => {
                if h.len() < 2 {
                    return Err(bad());
                }
                let l = u16::from_be_bytes([h[0], h[1]]) as usize;
                if h.len() < 2 + l {
                    return Err(bad());
                }
                (String::from_utf8_lossy(&h[2..2 + l]).to_string(), 2 + l)
            }
            _ => return Err(bad()),
        };
        h = &h[used..];
        out.push((name, val));
    }
    Ok(out)
}

fn fixed(h: &[u8], n: usize) -> Result<String, String> {
    if h.len() < n {
        return Err("malformed event-stream headers".into());
    }
    Ok(h[..n].iter().map(|b| format!("{b:02x}")).collect())
}

/// Why a stream failed, in terms the retry loop understands (status 0 = transport/corruption).
#[derive(Debug, Clone)]
pub struct StreamFail {
    pub status: u16,
    pub text: String,
}

enum Blk {
    Text(String),
    Tool {
        id: String,
        name: String,
        json: String,
    },
    Reasoning {
        text: String,
        signature: String,
        redacted: Option<String>,
    },
}

/// Folds ConverseStream events into a Converse-shaped response, emitting text / reasoning
/// deltas to the event channel as they arrive.
#[derive(Default)]
pub struct Assembler {
    blocks: BTreeMap<u64, Blk>,
    stop_reason: Option<String>,
    usage: Value,
    /// Whether any delta was already shown to the user.
    pub emitted: bool,
}

impl Assembler {
    pub fn finished(&self) -> bool {
        self.stop_reason.is_some()
    }

    pub fn feed(&mut self, f: &Frame, events: &EventTx) -> Result<(), StreamFail> {
        let mtype = f.header(":message-type").unwrap_or("event");
        let payload: Value = serde_json::from_slice(&f.payload).unwrap_or(Value::Null);
        match mtype {
            "exception" => {
                let ty = f.header(":exception-type").unwrap_or("UnknownException");
                let status = match ty {
                    "throttlingException" => 429,
                    "serviceUnavailableException" => 503,
                    "internalServerException" => 500,
                    "modelStreamErrorException" => 424,
                    "validationException" => 400,
                    _ => 500,
                };
                Err(StreamFail {
                    status,
                    text: format!(
                        "{}: {}",
                        ty,
                        payload
                            .get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or(&String::from_utf8_lossy(&f.payload))
                    ),
                })
            }
            "error" => Err(StreamFail {
                status: 500,
                text: format!(
                    "{}: {}",
                    f.header(":error-code").unwrap_or("error"),
                    f.header(":error-message").unwrap_or("")
                ),
            }),
            _ => {
                match f.header(":event-type").unwrap_or("") {
                    "contentBlockStart" => {
                        let i = idx(&payload);
                        if let Some(tu) = payload.pointer("/start/toolUse") {
                            let s = |k: &str| {
                                tu.get(k)
                                    .and_then(|x| x.as_str())
                                    .unwrap_or_default()
                                    .to_string()
                            };
                            self.blocks.insert(
                                i,
                                Blk::Tool {
                                    id: s("toolUseId"),
                                    name: s("name"),
                                    json: String::new(),
                                },
                            );
                        }
                    }
                    "contentBlockDelta" => self.delta(idx(&payload), &payload, events),
                    "messageStop" => {
                        self.stop_reason = Some(
                            payload
                                .get("stopReason")
                                .and_then(|s| s.as_str())
                                .unwrap_or("end_turn")
                                .to_string(),
                        )
                    }
                    "metadata" => {
                        if let Some(u) = payload.get("usage") {
                            self.usage = u.clone();
                        }
                    }
                    // messageStart, contentBlockStop and unknown future events carry nothing
                    // the assembled response needs.
                    _ => {}
                }
                Ok(())
            }
        }
    }

    fn delta(&mut self, i: u64, p: &Value, events: &EventTx) {
        let Some(d) = p.get("delta") else { return };
        if let Some(t) = d.get("text").and_then(|t| t.as_str()) {
            if let Blk::Text(s) = self
                .blocks
                .entry(i)
                .or_insert_with(|| Blk::Text(String::new()))
            {
                s.push_str(t);
            }
            if !t.is_empty() {
                self.emitted = true;
                let _ = events.send(Event::Text(t.to_string()));
            }
        } else if let Some(j) = d.pointer("/toolUse/input").and_then(|t| t.as_str()) {
            if let Some(Blk::Tool { json, .. }) = self.blocks.get_mut(&i) {
                json.push_str(j);
            }
        } else if let Some(r) = d.get("reasoningContent") {
            let b = self.blocks.entry(i).or_insert_with(|| Blk::Reasoning {
                text: String::new(),
                signature: String::new(),
                redacted: None,
            });
            if let Blk::Reasoning {
                text,
                signature,
                redacted,
            } = b
            {
                if let Some(t) = r.get("text").and_then(|t| t.as_str()) {
                    text.push_str(t);
                    if !t.is_empty() {
                        self.emitted = true;
                        let _ = events.send(Event::Thinking(t.to_string()));
                    }
                }
                if let Some(s) = r.get("signature").and_then(|t| t.as_str()) {
                    signature.push_str(s);
                }
                if let Some(s) = r.get("redactedContent").and_then(|t| t.as_str()) {
                    *redacted = Some(s.to_string());
                }
            }
        }
    }

    /// The assembled response, shaped like a non-streaming Converse reply.
    pub fn finish(self) -> Result<Value, StreamFail> {
        let Some(stop) = self.stop_reason else {
            return Err(StreamFail {
                status: 0,
                text: "stream ended before messageStop".into(),
            });
        };
        let content: Vec<Value> = self
            .blocks
            .into_values()
            .map(|b| match b {
                Blk::Text(t) => json!({"text": t}),
                Blk::Tool { id, name, json } => {
                    let input = if json.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(&json).unwrap_or_else(|_| json!({}))
                    };
                    json!({"toolUse": {"toolUseId": id, "name": name, "input": input}})
                }
                Blk::Reasoning {
                    text,
                    signature,
                    redacted,
                } => match redacted {
                    Some(r) => json!({"reasoningContent": {"redactedContent": r}}),
                    None => json!({"reasoningContent": {"reasoningText":
                        {"text": text, "signature": signature}}}),
                },
            })
            .collect();
        Ok(json!({
            "output": {"message": {"role": "assistant", "content": content}},
            "stopReason": stop,
            "usage": if self.usage.is_null() { json!({}) } else { self.usage },
        }))
    }
}

fn idx(p: &Value) -> u64 {
    p.get("contentBlockIndex")
        .and_then(|i| i.as_u64())
        .unwrap_or(0)
}

/// Encode one frame (test helper and conformance fixtures).
#[cfg(test)]
pub fn encode(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut h = Vec::new();
    for (k, v) in headers {
        h.push(k.len() as u8);
        h.extend_from_slice(k.as_bytes());
        h.push(7);
        h.extend_from_slice(&(v.len() as u16).to_be_bytes());
        h.extend_from_slice(v.as_bytes());
    }
    let total = (PRELUDE + h.len() + payload.len() + 4) as u32;
    let mut m = Vec::new();
    m.extend_from_slice(&total.to_be_bytes());
    m.extend_from_slice(&(h.len() as u32).to_be_bytes());
    let c = crc32(&m);
    m.extend_from_slice(&c.to_be_bytes());
    m.extend_from_slice(&h);
    m.extend_from_slice(payload);
    let c = crc32(&m);
    m.extend_from_slice(&c.to_be_bytes());
    m
}

#[cfg(test)]
pub fn event(ty: &str, payload: &Value) -> Vec<u8> {
    encode(
        &[
            (":event-type", ty),
            (":content-type", "application/json"),
            (":message-type", "event"),
        ],
        payload.to_string().as_bytes(),
    )
}

#[cfg(test)]
pub fn exception(ty: &str, msg: &str) -> Vec<u8> {
    encode(
        &[
            (":exception-type", ty),
            (":content-type", "application/json"),
            (":message-type", "exception"),
        ],
        json!({"message": msg}).to_string().as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn decodes_split_and_rejects_corruption() {
        let a = event("messageStart", &json!({"role": "assistant"}));
        let b = exception("throttlingException", "slow down");
        let mut d = Decoder::default();
        let all: Vec<u8> = [a.clone(), b.clone()].concat();
        let mut got = Vec::new();
        for byte in &all {
            d.push(&[*byte]);
            while let Some(f) = d.next_frame().unwrap() {
                got.push(f);
            }
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].header(":event-type"), Some("messageStart"));
        assert_eq!(
            got[1].header(":exception-type"),
            Some("throttlingException")
        );
        assert_eq!(d.pending(), 0);

        let mut bad = a.clone();
        let n = bad.len();
        bad[n - 6] ^= 0xFF;
        let mut d = Decoder::default();
        d.push(&bad);
        assert!(d.next_frame().unwrap_err().contains("message CRC"));
        let mut bad = a;
        bad[9] ^= 1;
        let mut d = Decoder::default();
        d.push(&bad);
        assert!(d.next_frame().unwrap_err().contains("prelude CRC"));
    }

    #[test]
    fn assembles_text_tool_reasoning_and_usage() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut a = Assembler::default();
        let evs = [
            ("messageStart", json!({"role": "assistant"})),
            (
                "contentBlockDelta",
                json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"text": "hm"}}}),
            ),
            (
                "contentBlockDelta",
                json!({"contentBlockIndex": 0, "delta": {"reasoningContent": {"signature": "sg"}}}),
            ),
            (
                "contentBlockDelta",
                json!({"contentBlockIndex": 1, "delta": {"text": "he"}}),
            ),
            (
                "contentBlockDelta",
                json!({"contentBlockIndex": 1, "delta": {"text": "llo"}}),
            ),
            ("contentBlockStop", json!({"contentBlockIndex": 1})),
            (
                "contentBlockStart",
                json!({"contentBlockIndex": 2, "start": {"toolUse": {"toolUseId": "t1", "name": "echo"}}}),
            ),
            (
                "contentBlockDelta",
                json!({"contentBlockIndex": 2, "delta": {"toolUse": {"input": "{\"x\":"}}}),
            ),
            (
                "contentBlockDelta",
                json!({"contentBlockIndex": 2, "delta": {"toolUse": {"input": "7}"}}}),
            ),
            ("messageStop", json!({"stopReason": "tool_use"})),
            (
                "metadata",
                json!({"usage": {"inputTokens": 3, "outputTokens": 4, "totalTokens": 7,
                    "cacheReadInputTokens": 1, "cacheWriteInputTokens": 2},
                    "metrics": {"latencyMs": 5}}),
            ),
        ];
        let mut d = Decoder::default();
        for (t, p) in &evs {
            d.push(&event(t, p));
            while let Some(f) = d.next_frame().unwrap() {
                a.feed(&f, &tx).unwrap();
            }
        }
        let v = a.finish().unwrap();
        let p = super::super::parse_response(&v).unwrap();
        assert_eq!(p.stop_reason, "tool_use");
        assert_eq!(p.usage.cache_read_tokens, 1);
        assert_eq!(p.usage.cache_write_tokens, 2);
        assert_eq!(p.reasoning.len(), 1);
        assert!(matches!(&p.blocks[0], crate::types::Block::Text { text } if text == "hello"));
        assert!(matches!(&p.blocks[1],
            crate::types::Block::ToolUse { input, .. } if input["x"] == 7));
        let mut texts = String::new();
        while let Ok(e) = rx.try_recv() {
            if let Event::Text(t) = e {
                texts.push_str(&t);
            }
        }
        assert_eq!(texts, "hello");
    }

    #[test]
    fn exception_frames_map_to_statuses_and_missing_stop_fails() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut d = Decoder::default();
        d.push(&exception("modelStreamErrorException", "boom"));
        let f = d.next_frame().unwrap().unwrap();
        let e = Assembler::default().feed(&f, &tx).unwrap_err();
        assert_eq!(e.status, 424);
        assert!(e.text.contains("boom"));
        assert_eq!(Assembler::default().finish().unwrap_err().status, 0);
    }
}
