//! Bedrock Runtime backend using the Converse API (non-streaming), with an in-process tool loop.
//!
//! Auth: `AWS_BEARER_TOKEN_BEDROCK`, else SigV4 with env keys, else `aws configure export-credentials`.
#[path = "creds.rs"]
pub mod creds;
#[path = "sigv4.rs"]
pub mod sigv4;

use super::Backend;
use crate::tools::ToolHost;
use crate::types::{
    Block, Event, EventTx, Message, Role, ToolSpec, TurnRequest, TurnResult, Usage,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use creds::{Auth, Resolved};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

pub const DEFAULT_MODEL: &str = "us.anthropic.claude-sonnet-4-5-20250929-v1:0";
const DEFAULT_MAX_TOKENS: u32 = 8192;

pub struct BedrockBackend {
    region: String,
    default_model: String,
    profile: Option<String>,
    endpoint: Option<String>,
    auth_override: Option<Auth>,
    max_retries: u32,
    backoff_base: Duration,
    max_tokens: u32,
    client: reqwest::Client,
    cached: Mutex<Option<Resolved>>,
}

impl BedrockBackend {
    pub fn new(region: impl Into<String>, default_model: impl Into<String>) -> Self {
        let m: String = default_model.into();
        Self {
            region: region.into(),
            default_model: if m.is_empty() {
                DEFAULT_MODEL.to_string()
            } else {
                m
            },
            profile: None,
            endpoint: None,
            auth_override: None,
            max_retries: 5,
            backoff_base: Duration::from_millis(500),
            max_tokens: DEFAULT_MAX_TOKENS,
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(30))
                .timeout(Duration::from_secs(600))
                .build()
                .unwrap_or_default(),
            cached: Mutex::new(None),
        }
    }
    /// AWS CLI profile used for `export-credentials`.
    pub fn with_profile(mut self, p: Option<String>) -> Self {
        self.profile = p;
        self
    }
    /// Override the base URL (e.g. `http://127.0.0.1:1234`), mainly for tests/VPC endpoints.
    pub fn with_endpoint(mut self, e: impl Into<String>) -> Self {
        self.endpoint = Some(e.into());
        self
    }
    /// Skip credential resolution and use this auth.
    pub fn with_auth(mut self, a: Auth) -> Self {
        self.auth_override = Some(a);
        self
    }
    pub fn with_retry(mut self, max_retries: u32, base: Duration) -> Self {
        self.max_retries = max_retries;
        self.backoff_base = base;
        self
    }
    pub fn with_max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = n;
        self
    }

    fn base_url(&self) -> String {
        match &self.endpoint {
            Some(e) => e.trim_end_matches('/').to_string(),
            None => format!("https://bedrock-runtime.{}.amazonaws.com", self.region),
        }
    }

    async fn auth(&self) -> Result<Auth> {
        if let Some(a) = &self.auth_override {
            return Ok(a.clone());
        }
        let mut g = self.cached.lock().await;
        if let Some(r) = g.as_ref() {
            if r.is_fresh() {
                return Ok(r.auth.clone());
            }
        }
        let r = creds::resolve(self.profile.as_deref()).await?;
        let a = r.auth.clone();
        *g = Some(r);
        Ok(a)
    }

    /// One Converse call with throttling/transient retry. Returns the parsed JSON response.
    async fn converse(&self, model: &str, body: &Value, events: &EventTx) -> Result<Value> {
        let payload = serde_json::to_vec(body)?;
        let enc_model = sigv4::uri_encode(model, false);
        let path = format!("/model/{enc_model}/converse");
        let base = self.base_url();
        let url = format!("{base}{path}");
        let host = url::host_of(&base);
        let mut attempt = 0u32;
        let mut refreshed = false;
        loop {
            let auth = self.auth().await?;
            let mut rb = self
                .client
                .post(&url)
                .header("content-type", "application/json")
                .body(payload.clone());
            match &auth {
                Auth::Bearer(t) => rb = rb.bearer_auth(t),
                Auth::Sigv4(c) => {
                    let amz_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
                    let hs = sigv4::sign(
                        &sigv4::SignParams {
                            method: "POST",
                            host: &host,
                            path: &path,
                            query: &[],
                            headers: &[],
                            body: &payload,
                            region: &self.region,
                            service: "bedrock",
                            amz_date: &amz_date,
                        },
                        c,
                    );
                    for (k, v) in hs {
                        rb = rb.header(k, v);
                    }
                }
            }
            let sent = rb.send().await;
            let mut retry_after: Option<Duration> = None;
            let (status, text) = match sent {
                Ok(resp) => {
                    let s = resp.status().as_u16();
                    retry_after = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .map(|n| Duration::from_secs(n.min(60)));
                    match resp.text().await {
                        Ok(t) => (s, t),
                        // A failure while reading the body is a transport error, not an empty reply.
                        Err(e) if attempt < self.max_retries => (0, e.to_string()),
                        Err(e) => {
                            return Err(anyhow!(e)).context("Bedrock response body read failed")
                        }
                    }
                }
                Err(e) => {
                    if attempt < self.max_retries && !e.is_builder() {
                        (0, e.to_string())
                    } else {
                        return Err(anyhow!(e)).context("Bedrock request failed");
                    }
                }
            };
            if (200..300).contains(&status) {
                return serde_json::from_str(&text)
                    .with_context(|| format!("invalid Converse response: {text}"));
            }
            // Expired/rotated credentials: drop the cache and retry once with fresh ones.
            let cred_rejected = status == 401
                || (status == 403
                    && (text.contains("ExpiredToken")
                        || text.contains("UnrecognizedClient")
                        || text.contains("security token")));
            if cred_rejected && !refreshed && self.auth_override.is_none() {
                refreshed = true;
                *self.cached.lock().await = None;
                continue;
            }
            let retryable = status == 0
                || status == 408
                || status == 424
                || status == 429
                || status == 500
                || status == 502
                || status == 503
                || status == 504
                || text.contains("ThrottlingException")
                || text.contains("ModelNotReadyException");
            if retryable && attempt < self.max_retries {
                let delay =
                    retry_after.unwrap_or_else(|| self.backoff_base * 2u32.pow(attempt.min(6)));
                let _ = events.send(Event::Notice(format!(
                    "Bedrock {} (HTTP {status}); retrying in {:.1}s ({}/{})",
                    if status == 429 {
                        "throttled"
                    } else {
                        "transient error"
                    },
                    delay.as_secs_f32(),
                    attempt + 1,
                    self.max_retries
                )));
                tokio::time::sleep(delay).await;
                attempt += 1;
                continue;
            }
            return Err(anyhow!(
                "Bedrock Converse error (HTTP {status}): {}",
                text.trim()
            ));
        }
    }
}

mod url {
    /// `host[:port]` of a base URL like `https://h:443` or `http://127.0.0.1:80`.
    pub fn host_of(base: &str) -> String {
        let s = base.split_once("://").map(|x| x.1).unwrap_or(base);
        s.split('/').next().unwrap_or(s).to_string()
    }
}

// ---------- JSON mapping ----------

pub fn block_to_json(b: &Block) -> Option<Value> {
    match b {
        Block::Text { text } if text.trim().is_empty() => None,
        Block::Text { text } => Some(json!({"text": text})),
        Block::ToolUse { id, name, input } => {
            Some(json!({"toolUse": {"toolUseId": id, "name": name, "input": input}}))
        }
        Block::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => {
            let c = if content.trim().is_empty() {
                "(no output)"
            } else {
                content.as_str()
            };
            Some(json!({"toolResult": {
                "toolUseId": tool_use_id,
                "content": [{"text": c}],
                "status": if *is_error { "error" } else { "success" }
            }}))
        }
    }
}

pub fn messages_to_json(msgs: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in msgs {
        let content: Vec<Value> = m.content.iter().filter_map(block_to_json).collect();
        if content.is_empty() {
            continue;
        }
        let role = if m.role == Role::User {
            "user"
        } else {
            "assistant"
        };
        // Converse requires alternating roles: merge consecutive same-role messages.
        if let Some(last) = out.last_mut() {
            if last["role"] == role {
                last["content"].as_array_mut().unwrap().extend(content);
                continue;
            }
        }
        out.push(json!({"role": role, "content": content}));
    }
    out
}

pub fn build_request(system: &str, msgs: &[Message], tools: &[ToolSpec], max_tokens: u32) -> Value {
    let mut body = json!({
        "messages": messages_to_json(msgs),
        "inferenceConfig": {"maxTokens": max_tokens},
    });
    if !system.trim().is_empty() {
        body["system"] = json!([{"text": system}]);
    }
    if !tools.is_empty() {
        let specs: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({"toolSpec": {
                    "name": t.name,
                    "description": if t.description.is_empty() { &t.name } else { &t.description },
                    "inputSchema": {"json": t.input_schema},
                }})
            })
            .collect();
        body["toolConfig"] = json!({"tools": specs});
    }
    body
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedResponse {
    pub blocks: Vec<Block>,
    pub stop_reason: String,
    pub usage: Usage,
}

pub fn parse_response(v: &Value) -> Result<ParsedResponse> {
    let content = v
        .pointer("/output/message/content")
        .and_then(|c| c.as_array())
        .ok_or_else(|| anyhow!("Converse response missing output.message.content"))?;
    let mut blocks = Vec::new();
    for c in content {
        if let Some(t) = c.get("text").and_then(|t| t.as_str()) {
            blocks.push(Block::Text {
                text: t.to_string(),
            });
        } else if let Some(tu) = c.get("toolUse") {
            blocks.push(Block::ToolUse {
                id: tu
                    .get("toolUseId")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string(),
                name: tu
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string(),
                input: tu.get("input").cloned().unwrap_or_else(|| json!({})),
            });
        }
    }
    let n = |k: &str| {
        v.pointer(&format!("/usage/{k}"))
            .and_then(|x| x.as_u64())
            .unwrap_or(0)
    };
    Ok(ParsedResponse {
        blocks,
        stop_reason: v
            .get("stopReason")
            .and_then(|s| s.as_str())
            .unwrap_or("end_turn")
            .to_string(),
        usage: Usage {
            input_tokens: n("inputTokens"),
            output_tokens: n("outputTokens"),
        },
    })
}

#[async_trait]
impl Backend for BedrockBackend {
    fn name(&self) -> &'static str {
        "bedrock"
    }

    async fn run_turn(
        &self,
        req: TurnRequest,
        tools: Arc<dyn ToolHost>,
        events: EventTx,
    ) -> Result<TurnResult> {
        let model = req
            .model
            .clone()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| self.default_model.clone());
        let specs = tools.specs();
        let mut history = req.messages.clone();
        let mut result = TurnResult::default();
        let mut finished = false;

        for _ in 0..req.max_iterations.max(1) {
            let body = build_request(&req.system, &history, &specs, self.max_tokens);
            let parsed = match self.converse(&model, &body, &events).await {
                Ok(raw) => parse_response(&raw),
                Err(e) => Err(e),
            };
            let parsed = match parsed {
                Ok(p) => p,
                Err(e) => return Err(super::fail(result, e)),
            };
            result.usage.add(&parsed.usage);
            let _ = events.send(Event::Usage(parsed.usage.clone()));

            let mut text = String::new();
            for b in &parsed.blocks {
                if let Block::Text { text: t } = b {
                    text.push_str(t);
                    let _ = events.send(Event::Text(t.clone()));
                }
            }
            // A toolUse that will not be answered (e.g. max_tokens truncation) must not enter the
            // history, or every later Converse call is rejected.
            let continues = parsed.stop_reason == "tool_use"
                && parsed
                    .blocks
                    .iter()
                    .any(|b| matches!(b, Block::ToolUse { .. }));
            let mut kept = parsed.blocks.clone();
            if !continues {
                kept.retain(|b| !matches!(b, Block::ToolUse { .. }));
                if kept
                    .iter()
                    .all(|b| matches!(b, Block::Text { text } if text.trim().is_empty()))
                {
                    kept = vec![Block::Text {
                        text: "(response truncated before completing a tool call)".into(),
                    }];
                }
            }
            let assistant = Message {
                role: Role::Assistant,
                content: kept,
            };
            history.push(assistant.clone());
            result.new_messages.push(assistant);
            if !text.is_empty() {
                result.text = text;
            }

            let calls: Vec<(String, String, Value)> = parsed
                .blocks
                .iter()
                .filter_map(|b| match b {
                    Block::ToolUse { id, name, input } => {
                        Some((id.clone(), name.clone(), input.clone()))
                    }
                    _ => None,
                })
                .collect();
            if !continues {
                if parsed.stop_reason == "max_tokens" {
                    let _ =
                        events.send(Event::Notice("model output truncated (max_tokens)".into()));
                }
                finished = true;
                break;
            }

            let mut results = Vec::new();
            for (id, name, input) in calls {
                let _ = events.send(Event::ToolStart {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                });
                let out = tools.execute(&name, input).await;
                let _ = events.send(Event::ToolEnd {
                    id: id.clone(),
                    output: out.content.clone(),
                    is_error: out.is_error,
                });
                results.push(Block::ToolResult {
                    tool_use_id: id,
                    content: out.content,
                    is_error: out.is_error,
                });
            }
            let um = Message {
                role: Role::User,
                content: results,
            };
            history.push(um.clone());
            result.new_messages.push(um);
        }

        if !finished {
            let _ = events.send(Event::Notice(format!(
                "stopped: reached max_iterations ({})",
                req.max_iterations
            )));
            if result.text.is_empty() {
                result.text = format!("(stopped after {} iterations)", req.max_iterations);
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolOutput;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Serves canned (status, body) replies in order; records raw requests.
    async fn mock(replies: Vec<(u16, String)>) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let reqs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let r2 = reqs.clone();
        tokio::spawn(async move {
            for (status, body) in replies {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = s.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    let txt = String::from_utf8_lossy(&buf).to_string();
                    if let Some(i) = txt.find("\r\n\r\n") {
                        let cl = txt[..i]
                            .to_lowercase()
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if buf.len() >= i + 4 + cl {
                            break;
                        }
                    }
                }
                r2.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf).to_string());
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
                let _ = s.shutdown().await;
            }
        });
        (format!("http://{addr}"), reqs)
    }

    struct Tools(AtomicUsize);
    #[async_trait]
    impl ToolHost for Tools {
        fn specs(&self) -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: "echo".into(),
                description: "echo".into(),
                input_schema: json!({"type":"object"}),
            }]
        }
        async fn execute(&self, name: &str, input: Value) -> ToolOutput {
            self.0.fetch_add(1, Ordering::SeqCst);
            ToolOutput::ok(format!("{name}:{}", input["x"]))
        }
    }

    fn tool_use_resp() -> String {
        json!({"output":{"message":{"role":"assistant","content":[
            {"text":"calling"},{"toolUse":{"toolUseId":"t1","name":"echo","input":{"x":1}}}]}},
            "stopReason":"tool_use","usage":{"inputTokens":10,"outputTokens":5}})
        .to_string()
    }
    fn end_resp(t: &str) -> String {
        json!({"output":{"message":{"role":"assistant","content":[{"text":t}]}},
            "stopReason":"end_turn","usage":{"inputTokens":20,"outputTokens":7}})
        .to_string()
    }
    fn req(max: u32) -> TurnRequest {
        TurnRequest {
            session_id: "s".into(),
            backend_session_id: None,
            system: "sys".into(),
            messages: vec![Message::user_text("hi")],
            model: Some("us.anthropic.m-v1:0".into()),
            cwd: ".".into(),
            max_iterations: max,
            env: vec![],
        }
    }
    fn backend(url: &str) -> BedrockBackend {
        BedrockBackend::new("us-east-1", "m")
            .with_endpoint(url)
            .with_auth(Auth::Bearer("TOK".into()))
            .with_retry(3, Duration::from_millis(5))
    }

    #[test]
    fn request_mapping() {
        let msgs = vec![
            Message::user_text("hi"),
            Message {
                role: Role::Assistant,
                content: vec![
                    Block::Text { text: "".into() },
                    Block::ToolUse {
                        id: "a".into(),
                        name: "n".into(),
                        input: json!({"k":1}),
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![Block::ToolResult {
                    tool_use_id: "a".into(),
                    content: "bad".into(),
                    is_error: true,
                }],
            },
        ];
        let spec = ToolSpec {
            name: "n".into(),
            description: "d".into(),
            input_schema: json!({"type":"object"}),
        };
        let b = build_request("S", &msgs, &[spec], 100);
        assert_eq!(b["system"][0]["text"], "S");
        assert_eq!(b["messages"].as_array().unwrap().len(), 3);
        assert_eq!(b["messages"][1]["content"].as_array().unwrap().len(), 1);
        assert_eq!(b["messages"][1]["content"][0]["toolUse"]["toolUseId"], "a");
        assert_eq!(
            b["messages"][2]["content"][0]["toolResult"]["status"],
            "error"
        );
        assert_eq!(
            b["toolConfig"]["tools"][0]["toolSpec"]["inputSchema"]["json"]["type"],
            "object"
        );
        assert_eq!(b["inferenceConfig"]["maxTokens"], 100);
    }

    #[test]
    fn merges_same_role() {
        let m = messages_to_json(&[Message::user_text("a"), Message::user_text("b")]);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn response_parsing() {
        let p = parse_response(&serde_json::from_str(&tool_use_resp()).unwrap()).unwrap();
        assert_eq!(p.stop_reason, "tool_use");
        assert_eq!(
            p.usage,
            Usage {
                input_tokens: 10,
                output_tokens: 5
            }
        );
        assert_eq!(p.blocks.len(), 2);
        assert!(parse_response(&json!({})).is_err());
    }

    #[tokio::test]
    async fn tool_loop_with_throttle_retry() {
        let (url, reqs) = mock(vec![
            (429, r#"{"message":"slow down"}"#.into()),
            (200, tool_use_resp()),
            (200, end_resp("done")),
        ])
        .await;
        let be = backend(&url);
        let tools = Arc::new(Tools(AtomicUsize::new(0)));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let r = be.run_turn(req(5), tools.clone(), tx).await.unwrap();
        assert_eq!(r.text, "done");
        assert_eq!(tools.0.load(Ordering::SeqCst), 1);
        assert_eq!(r.new_messages.len(), 3);
        assert_eq!(
            r.usage,
            Usage {
                input_tokens: 30,
                output_tokens: 12
            }
        );
        let mut kinds = Vec::new();
        while let Ok(e) = rx.try_recv() {
            kinds.push(match e {
                Event::Text(_) => "text",
                Event::ToolStart { .. } => "start",
                Event::ToolEnd { output, .. } => {
                    assert_eq!(output, "echo:1");
                    "end"
                }
                Event::Usage(_) => "usage",
                Event::Notice(_) => "notice",
            });
        }
        assert!(kinds.contains(&"notice") && kinds.contains(&"start") && kinds.contains(&"end"));
        let rs = reqs.lock().unwrap();
        assert_eq!(rs.len(), 3);
        assert!(rs[0].starts_with("POST /model/us.anthropic.m-v1%3A0/converse"));
        assert!(rs[0].to_lowercase().contains("authorization: bearer tok"));
        assert!(rs[2].contains("toolResult"));
    }

    #[tokio::test]
    async fn iteration_cap() {
        let (url, _r) = mock(vec![(200, tool_use_resp()), (200, tool_use_resp())]).await;
        let be = backend(&url);
        let tools = Arc::new(Tools(AtomicUsize::new(0)));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let r = be.run_turn(req(2), tools.clone(), tx).await.unwrap();
        assert_eq!(tools.0.load(Ordering::SeqCst), 2);
        assert_eq!(r.text, "calling");
        let mut capped = false;
        while let Ok(e) = rx.try_recv() {
            if let Event::Notice(n) = e {
                capped |= n.contains("max_iterations");
            }
        }
        assert!(capped);
    }

    #[tokio::test]
    async fn sigv4_headers_sent_and_hard_error() {
        let (url, reqs) = mock(vec![(400, r#"{"message":"bad"}"#.into())]).await;
        let be = BedrockBackend::new("us-east-1", "m")
            .with_endpoint(&url)
            .with_auth(Auth::Sigv4(sigv4::Credentials {
                access_key: "AK".into(),
                secret_key: "SK".into(),
                session_token: Some("ST".into()),
            }));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut rq = req(1);
        rq.model = None;
        let e = be
            .run_turn(rq, Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("HTTP 400"));
        let r = reqs.lock().unwrap()[0].to_lowercase();
        assert!(r.contains("authorization: aws4-hmac-sha256 credential=ak/"));
        assert!(r.contains("x-amz-security-token: st"));
        assert!(r.contains("/model/m/converse"));
    }
}
