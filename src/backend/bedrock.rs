//! Bedrock Runtime backend using the Converse API (ConverseStream, falling back to plain Converse), with an in-process tool loop.
//!
//! Auth: `AWS_BEARER_TOKEN_BEDROCK`, else SigV4 with env keys, else `aws configure export-credentials`.
#[path = "creds.rs"]
pub mod creds;
#[path = "eventstream.rs"]
pub mod eventstream;
#[path = "sigv4.rs"]
pub mod sigv4;

use super::Backend;
use crate::ctl::{classify, ErrKind, FallbackChain, KindError};
use crate::models::{Effort, EffortMode, ModelInfo};
use crate::tools::{ToolHost, ToolOutput};
use crate::types::{
    Block, Event, EventTx, Message, Role, ToolSpec, TurnRequest, TurnResult, Usage,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use creds::{Auth, Resolved};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

pub const DEFAULT_MODEL: &str = "us.anthropic.claude-sonnet-4-5-20250929-v1:0";
const DEFAULT_MAX_TOKENS: u32 = 8192;

/// Why a Bedrock call failed, coarsely. Typed so callers (fallback chains, adaptive concurrency)
/// can react to throttling/overload without parsing messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailKind {
    /// 429 / ThrottlingException: our request rate is too high.
    Throttled,
    /// 529 / 503 / ServiceUnavailable / "overloaded": the model or service is out of capacity.
    Overloaded,
    /// Other retryable trouble (5xx, timeouts, transport errors, model not ready).
    Transient,
    /// Not retryable (validation, access denied, ...).
    Other,
}

impl FailKind {
    /// Throttle or overload: the signal for backing off / switching to a fallback model.
    pub fn is_capacity(self) -> bool {
        matches!(self, FailKind::Throttled | FailKind::Overloaded)
    }
}

/// Classify an HTTP status (0 = transport error) plus response body.
pub fn classify_failure(status: u16, body: &str) -> FailKind {
    let b = body.to_ascii_lowercase();
    if status == 429
        || b.contains("throttlingexception")
        || b.contains("too many requests")
        || b.contains("rate exceeded")
    {
        FailKind::Throttled
    } else if status == 529
        || status == 503
        || b.contains("overloaded")
        || b.contains("serviceunavailableexception")
    {
        FailKind::Overloaded
    } else if matches!(status, 0 | 408 | 424 | 500 | 502 | 504)
        || b.contains("modelnotreadyexception")
        || b.contains("modeltimeoutexception")
        || b.contains("internalserverexception")
    {
        FailKind::Transient
    } else {
        FailKind::Other
    }
}

/// Final error of a Converse call; downcast from `anyhow::Error` to inspect `kind`.
#[derive(Debug, Clone)]
pub struct BedrockError {
    pub kind: FailKind,
    pub status: u16,
    pub body: String,
    /// Retries consumed before giving up.
    pub retries: u32,
}

impl std::fmt::Display for BedrockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Bedrock Converse error (HTTP {}): {}",
            self.status,
            self.body.trim()
        )
    }
}
impl std::error::Error for BedrockError {}

/// Reported to the overload hook on every throttle/overload response.
#[derive(Debug, Clone)]
pub struct OverloadEvent {
    pub kind: FailKind,
    pub status: u16,
    pub model: String,
    /// 0-based retry attempt that just failed.
    pub attempt: u32,
    /// Delay before the next try; `None` when retries are exhausted (the call is failing).
    pub retry_in: Option<Duration>,
}

pub type OverloadHook = Arc<dyn Fn(&OverloadEvent) + Send + Sync>;

/// Per-request knobs derived from the model row and backend settings.
#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    pub effort: Option<Effort>,
    pub cache: bool,
    pub info: Option<ModelInfo>,
}

impl RequestOptions {
    /// Extended-thinking budget in effect, if any.
    pub fn thinking_budget(&self) -> Option<u32> {
        match (&self.info, self.effort) {
            (Some(i), Some(e)) if i.effort == EffortMode::Thinking => {
                // Leave room under the model's output cap for the visible answer.
                Some(
                    e.thinking_budget()
                        .min(i.max_output.saturating_sub(4096).max(1024)),
                )
            }
            _ => None,
        }
    }
    /// `additionalModelRequestFields` for the chosen effort, if the model takes any.
    pub fn additional_fields(&self) -> Option<Value> {
        let i = self.info.as_ref()?;
        let base = match (i.effort, self.effort) {
            (EffortMode::Thinking, Some(_)) => Some(json!({
                "thinking": {"type": "enabled", "budget_tokens": self.thinking_budget()?}
            })),
            (EffortMode::Native, Some(e)) => Some(json!({
                "anthropic_beta": ["effort-2025-11-24"],
                "output_config": {"effort": e.native_level()}
            })),
            _ => None,
        };
        if !i.window_1m {
            return base;
        }
        // 1M-context models need the context-1m beta on every request.
        let mut v = base.unwrap_or_else(|| json!({}));
        let mut betas: Vec<Value> = v
            .get("anthropic_beta")
            .and_then(|b| b.as_array().cloned())
            .unwrap_or_default();
        betas.push(json!("context-1m-2025-08-07"));
        v["anthropic_beta"] = Value::Array(betas);
        Some(v)
    }
    fn caching(&self) -> bool {
        self.cache && self.info.as_ref().is_some_and(|i| i.caching)
    }
}

fn cache_point() -> Value {
    json!({"cachePoint": {"type": "default"}})
}

pub struct BedrockBackend {
    effort: Option<Effort>,
    prompt_cache: bool,
    overload_hook: Option<OverloadHook>,
    region: String,
    default_model: String,
    profile: Option<String>,
    endpoint: Option<String>,
    auth_override: Option<Auth>,
    max_retries: u32,
    backoff_base: Duration,
    max_tokens: u32,
    min_tps: f64,
    streaming: bool,
    /// Models that rejected ConverseStream; they use plain Converse from then on.
    no_stream: std::sync::Mutex<std::collections::HashSet<String>>,
    client: reqwest::Client,
    cached: Mutex<Option<Resolved>>,
}

impl BedrockBackend {
    pub fn new(region: impl Into<String>, default_model: impl Into<String>) -> Self {
        let m: String = default_model.into();
        let off = |k: &str| {
            std::env::var(k)
                .map(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "0" | "off" | "false" | "no"
                    )
                })
                .unwrap_or(false)
        };
        Self {
            effort: std::env::var("DEV_TEAM_EFFORT")
                .ok()
                .and_then(|v| Effort::parse(&v).ok().flatten()),
            prompt_cache: !off("DEV_TEAM_PROMPT_CACHE"),
            overload_hook: None,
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
            min_tps: 20.0,
            streaming: !off("DEV_TEAM_BEDROCK_STREAMING"),
            no_stream: Default::default(),
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(30))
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
    /// Slowest generation rate (tokens/s) assumed when sizing timeouts for the non-streaming
    /// Converse call, whose response only arrives once the whole generation is done.
    pub fn with_min_tokens_per_sec(mut self, tps: f64) -> Self {
        self.min_tps = tps.max(0.001);
        self
    }
    /// Use ConverseStream (default). Off: always the non-streaming Converse call. Config key
    /// `bedrock_streaming`, env `DEV_TEAM_BEDROCK_STREAMING=off`.
    pub fn with_streaming(mut self, on: bool) -> Self {
        self.streaming = on;
        self
    }
    pub fn with_max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = n;
        self
    }
    /// Reasoning effort (extended thinking / native effort, per model). Env default:
    /// `DEV_TEAM_EFFORT`.
    pub fn with_effort(mut self, e: Option<Effort>) -> Self {
        self.effort = e;
        self
    }
    /// Toggle prompt caching (cachePoint markers). Env: `DEV_TEAM_PROMPT_CACHE=off`.
    pub fn with_prompt_cache(mut self, on: bool) -> Self {
        self.prompt_cache = on;
        self
    }
    /// Called on every throttle/overload response (and when retries are exhausted).
    pub fn with_overload_hook(mut self, h: OverloadHook) -> Self {
        self.overload_hook = Some(h);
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
    async fn converse(
        &self,
        model: &str,
        body: &Value,
        events: &EventTx,
        idle: Option<Duration>,
    ) -> Result<(Value, bool)> {
        let payload = serde_json::to_vec(body)?;
        // Converse is not streaming: nothing arrives until generation completes, so both the
        // "idle" limit and the total limit must cover the time to generate maxTokens.
        let allowance = Duration::from_secs_f64(
            body.pointer("/inferenceConfig/maxTokens")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                / self.min_tps,
        );
        let idle_base = idle;
        let total = Duration::from_secs(600).max(allowance + Duration::from_secs(60));
        let enc_model = sigv4::uri_encode(model, false);
        let base = self.base_url();
        let host = url::host_of(&base);
        let mut streaming =
            self.streaming && !self.no_stream.lock().is_ok_and(|g| g.contains(model));
        let mut attempt = 0u32;
        let mut refreshed = false;
        loop {
            // ConverseStream sends chunks continuously, so only plain Converse needs the
            // generation allowance on top of the configured idle limit.
            let idle = idle_base.map(|d| if streaming { d } else { d + allowance });
            let path = format!(
                "/model/{enc_model}/{}",
                if streaming {
                    "converse-stream"
                } else {
                    "converse"
                }
            );
            let url = format!("{base}{path}");
            let auth = self.auth().await?;
            let mut rb = self
                .client
                .post(&url)
                .header("content-type", "application/json")
                .timeout(total)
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
            // `idle` bounds each wait for the server (headers, then body); expiry is a
            // status-0 transport failure classified as a timeout and retried per policy.
            let sent = match idle {
                Some(d) => tokio::time::timeout(d, rb.send()).await.ok(),
                None => Some(rb.send().await),
            };
            let mut retry_after: Option<Duration> = None;
            let timed_out = || {
                format!(
                    "request timed out after {}s of inactivity",
                    idle.map(|d| d.as_secs_f32()).unwrap_or(0.0)
                )
            };
            let mut stream_err = false;
            let (status, text) = match sent {
                None => (0, timed_out()),
                Some(Ok(resp)) if streaming && resp.status().is_success() => {
                    match self.read_stream(resp, idle, events).await {
                        Ok(v) => return Ok((v, true)),
                        Err(f) => {
                            stream_err = true;
                            (f.status, f.text)
                        }
                    }
                }
                Some(Ok(resp)) => {
                    let s = resp.status().as_u16();
                    retry_after = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .map(|n| Duration::from_secs(n.min(60)));
                    let body_read = match idle {
                        Some(d) => tokio::time::timeout(d, resp.text()).await.ok(),
                        None => Some(resp.text().await),
                    };
                    match body_read.unwrap_or_else(|| Ok(timed_out())) {
                        Ok(t) => (s, t),
                        // A failure while reading the body is a transport error, not an empty reply.
                        Err(e) if attempt < self.max_retries => (0, e.to_string()),
                        Err(e) => {
                            return Err(anyhow!(e)).context("Bedrock response body read failed")
                        }
                    }
                }
                Some(Err(e)) => {
                    if attempt < self.max_retries && !e.is_builder() {
                        (0, e.to_string())
                    } else {
                        return Err(anyhow!(e)).context("Bedrock request failed");
                    }
                }
            };
            if (200..300).contains(&status) {
                return serde_json::from_str(&text)
                    .map(|v| (v, false))
                    .with_context(|| format!("invalid Converse response: {text}"));
            }
            if streaming && stream_rejected(status, &text) {
                if let Ok(mut g) = self.no_stream.lock() {
                    g.insert(model.to_string());
                }
                let _ = events.send(Event::Notice(format!(
                    "model {model} rejected streaming (HTTP {status}); using non-streaming Converse"
                )));
                streaming = false;
                continue;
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
            let kind = classify_failure(status, &text);
            let retryable = kind != FailKind::Other;
            if retryable && attempt < self.max_retries {
                let delay = retry_after.unwrap_or_else(|| jittered(self.backoff_base, attempt));
                if kind.is_capacity() {
                    self.fire_hook(kind, status, model, attempt, Some(delay));
                }
                if stream_err {
                    let _ = events.send(Event::Notice(
                        "stream failed mid-response; any partial output is discarded; retrying"
                            .into(),
                    ));
                }
                let _ = events.send(Event::Notice(format!(
                    "Bedrock {} (HTTP {status}); retrying in {:.1}s ({}/{})",
                    match kind {
                        FailKind::Throttled => "throttled",
                        FailKind::Overloaded => "overloaded",
                        _ => "transient error",
                    },
                    delay.as_secs_f32(),
                    attempt + 1,
                    self.max_retries
                )));
                tokio::time::sleep(delay).await;
                attempt += 1;
                continue;
            }
            if kind.is_capacity() {
                self.fire_hook(kind, status, model, attempt, None);
            }
            return Err(anyhow::Error::new(BedrockError {
                kind,
                status,
                body: text,
                retries: attempt,
            }));
        }
    }

    /// Read a ConverseStream body to completion. `idle` bounds the wait for each chunk.
    async fn read_stream(
        &self,
        resp: reqwest::Response,
        idle: Option<Duration>,
        events: &EventTx,
    ) -> Result<Value, eventstream::StreamFail> {
        let mut emitted = false;
        let r = self
            .read_stream_inner(resp, idle, events, &mut emitted)
            .await;
        if r.is_err() && emitted {
            // Live deltas already went out; tell consumers to discard them before any retry.
            let _ = events.send(Event::Retract);
        }
        r
    }

    async fn read_stream_inner(
        &self,
        resp: reqwest::Response,
        idle: Option<Duration>,
        events: &EventTx,
        emitted: &mut bool,
    ) -> Result<Value, eventstream::StreamFail> {
        use futures::StreamExt;
        let fail = |status, text: String| eventstream::StreamFail { status, text };
        let mut body = resp.bytes_stream();
        let mut dec = eventstream::Decoder::default();
        let mut asm = eventstream::Assembler::default();
        loop {
            let next = match idle {
                Some(d) => match tokio::time::timeout(d, body.next()).await {
                    Ok(n) => n,
                    Err(_) => {
                        return Err(fail(
                            0,
                            format!("request timed out after {}s of inactivity", d.as_secs_f32()),
                        ))
                    }
                },
                None => body.next().await,
            };
            match next {
                Some(Ok(chunk)) => dec.push(&chunk),
                Some(Err(e)) => return Err(fail(0, format!("stream read failed: {e}"))),
                None => break,
            }
            while let Some(f) = dec.next_frame().map_err(|e| fail(0, e))? {
                let r = asm.feed(&f, events);
                *emitted = asm.emitted;
                r?;
            }
        }
        if dec.pending() > 0 {
            return Err(fail(0, "stream ended inside a frame".into()));
        }
        asm.finish()
    }

    fn fire_hook(
        &self,
        kind: FailKind,
        status: u16,
        model: &str,
        attempt: u32,
        d: Option<Duration>,
    ) {
        if let Some(h) = &self.overload_hook {
            h(&OverloadEvent {
                kind,
                status,
                model: model.to_string(),
                attempt,
                retry_in: d,
            });
        }
    }
}

/// A 4xx that says this model/profile/credential cannot stream (as opposed to a bad request).
fn stream_rejected(status: u16, body: &str) -> bool {
    let b = body.to_ascii_lowercase();
    matches!(status, 400 | 403 | 404 | 405 | 501)
        && b.contains("stream")
        && !b.contains("throttl")
        && !b.contains("too long")
}

/// Exponential backoff with 50-100% jitter, capped at 60s.
fn jittered(base: Duration, attempt: u32) -> Duration {
    let full = (base * 2u32.pow(attempt.min(6))).min(Duration::from_secs(60));
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    full.mul_f64(0.5 + (n % 1000) as f64 / 2000.0)
}

impl BedrockBackend {
    /// `converse` with cancellation and the model fallback chain. After the active model spends
    /// its retry budget on a throttle/overload/timeout/5xx error, the next candidate is tried;
    /// the swap is sticky for the rest of the turn (`chain` is owned by the caller). Safe at any
    /// point of the turn: Converse is non-streaming and tool side effects live in `history`.
    async fn converse_chain(
        &self,
        chain: &mut FallbackChain,
        build: &(dyn Fn(&str) -> Value + Sync),
        events: &EventTx,
        ctl: &crate::ctl::TurnControl,
    ) -> Result<(Value, bool)> {
        loop {
            let model = chain.active().to_string();
            // Effort/thinking fields, cache points and replayed reasoning are model-specific.
            let body = build(&model);
            let r = ctl
                .cancel
                .guard(self.converse(&model, &body, events, ctl.idle_timeout))
                .await;
            let err = match r {
                Err(cancelled) => return Err(cancelled.into()),
                Ok(Ok(v)) => return Ok(v),
                Ok(Err(e)) => e,
            };
            let kind = classify(&err);
            if kind.fallback_eligible() {
                if let Some(next) = chain.advance() {
                    let _ = events.send(Event::Notice(format!(
                        "model {model} failed ({kind}); falling back to {next}"
                    )));
                    continue;
                }
            }
            if chain.swapped() {
                return Err(err.context(format!(
                    "fallback chain exhausted (tried: {})",
                    chain.tried().join(" -> ")
                )));
            }
            return Err(err);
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
        Block::Text { text } | Block::Harness { text } if text.trim().is_empty() => None,
        Block::Text { text } | Block::Harness { text } => Some(json!({"text": text})),
        Block::ToolUse { id, name, input } => {
            Some(json!({"toolUse": {"toolUseId": id, "name": name, "input": input}}))
        }
        Block::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => {
            let (text, imgs) = crate::computer_use::split_images(content);
            let c = if text.trim().is_empty() {
                "(no output)"
            } else {
                text.as_str()
            };
            let mut parts = vec![json!({"text": c})];
            for (f, d) in imgs {
                parts.push(json!({"image": {"format": f, "source": {"bytes": d}}}));
            }
            Some(json!({"toolResult": {
                "toolUseId": tool_use_id,
                "content": parts,
                "status": if *is_error { "error" } else { "success" }
            }}))
        }
    }
}

pub fn messages_to_json(msgs: &[Message]) -> Vec<Value> {
    messages_to_json_with(msgs, &HashMap::new())
}

/// `reasoning` maps a toolUse id to the model's raw `reasoningContent` blocks that preceded it;
/// Bedrock requires them to be replayed ahead of the toolUse when extended thinking is on.
pub fn messages_to_json_with(
    msgs: &[Message],
    reasoning: &HashMap<String, Vec<Value>>,
) -> Vec<Value> {
    let pruned = crate::computer_use::prune_old_images(msgs, 3);
    let msgs: &[Message] = pruned.as_deref().unwrap_or(msgs);
    let mut out: Vec<Value> = Vec::new();
    for m in msgs {
        let mut content: Vec<Value> = m.content.iter().filter_map(block_to_json).collect();
        if m.role == Role::Assistant {
            let prior = m.content.iter().find_map(|b| match b {
                Block::ToolUse { id, .. } => reasoning.get(id),
                _ => None,
            });
            if let Some(r) = prior {
                content.splice(0..0, r.iter().cloned());
            }
        }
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
    build_request_with(
        system,
        msgs,
        tools,
        max_tokens,
        &RequestOptions::default(),
        &HashMap::new(),
    )
}

pub fn build_request_with(
    system: &str,
    msgs: &[Message],
    tools: &[ToolSpec],
    max_tokens: u32,
    opts: &RequestOptions,
    reasoning: &HashMap<String, Vec<Value>>,
) -> Value {
    let mut max_tokens = max_tokens;
    if let Some(budget) = opts.thinking_budget() {
        // maxTokens must exceed the thinking budget; stay within the model's output cap.
        max_tokens = max_tokens.max(budget + 4096);
        if let Some(i) = &opts.info {
            max_tokens = max_tokens.min(i.max_output);
        }
    }
    let mut body = json!({
        "messages": messages_to_json_with(msgs, reasoning),
        "inferenceConfig": {"maxTokens": max_tokens},
    });
    if !system.trim().is_empty() {
        body["system"] = json!([{"text": system}]);
        if opts.caching() {
            body["system"].as_array_mut().unwrap().push(cache_point());
        }
    }
    if let Some(extra) = opts.additional_fields() {
        body["additionalModelRequestFields"] = extra;
    }
    if !tools.is_empty() {
        // Bedrock rejects a request that defines the same tool name twice; the first definition wins.
        let mut seen = std::collections::HashSet::new();
        let present: std::collections::HashSet<&str> =
            tools.iter().map(|t| t.name.as_str()).collect();
        // Deterministic order (builtins first, then by name): a shuffled `tools` array misses the cache.
        let builtin: std::collections::HashSet<String> = crate::tools::builtin::builtin_specs()
            .into_iter()
            .map(|t| t.name)
            .collect();
        let mut sorted: Vec<&ToolSpec> = tools.iter().collect();
        sorted.sort_by(|a, b| {
            (!builtin.contains(&a.name), &a.name).cmp(&(!builtin.contains(&b.name), &b.name))
        });
        let specs: Vec<Value> = sorted
            .into_iter()
            // Aliases stay accepted at dispatch but are not advertised twice.
            .filter(|t| {
                !ADVERTISE_ALIASES
                    .iter()
                    .any(|(alias, canon)| *alias == t.name && present.contains(canon))
            })
            .filter(|t| seen.insert(t.name.clone()))
            .map(|t| {
                json!({"toolSpec": {
                    "name": t.name,
                    "description": if t.description.is_empty() { &t.name } else { &t.description },
                    "inputSchema": {"json": t.input_schema},
                }})
            })
            .collect();
        let mut specs = specs;
        if opts.caching() {
            specs.push(cache_point());
        }
        body["toolConfig"] = json!({"tools": specs});
    }
    if opts.caching() {
        // Cache everything up to the newest message so the next iteration/turn reads it.
        if let Some(last) = body["messages"]
            .as_array_mut()
            .and_then(|m| m.last_mut())
            .and_then(|m| m["content"].as_array_mut())
        {
            last.push(cache_point());
        }
    }
    body
}

/// (alias, canonical): tools registered twice with identical schemas; only the canonical one is
/// sent to the model (the alias still dispatches).
const ADVERTISE_ALIASES: &[(&str, &str)] = &[
    ("run_spawn", "spawn_run"),
    ("spawn_wait", "run_wait"),
    ("spawn_status", "run_status"),
    ("spawn_steer", "run_steer"),
    ("spawn_continue", "run_continue"),
    ("run_sub_agents", "spawn_sub_agents"),
    ("spawn_list", "run_list"),
    ("spawn_cancel", "run_cancel"),
    ("spawn_release", "run_release"),
    ("send_notification", "notify"),
    ("local_knowledge_search", "knowledge_search"),
];

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedResponse {
    pub blocks: Vec<Block>,
    pub stop_reason: String,
    pub usage: Usage,
    /// Raw `reasoningContent` blocks (extended thinking), in order.
    pub reasoning: Vec<Value>,
}

pub fn parse_response(v: &Value) -> Result<ParsedResponse> {
    let content = v
        .pointer("/output/message/content")
        .and_then(|c| c.as_array())
        .ok_or_else(|| anyhow!("Converse response missing output.message.content"))?;
    let mut blocks = Vec::new();
    let mut reasoning = Vec::new();
    for c in content {
        if c.get("reasoningContent").is_some() {
            reasoning.push(c.clone());
        } else if let Some(t) = c.get("text").and_then(|t| t.as_str()) {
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
            cache_read_tokens: n("cacheReadInputTokens"),
            cache_write_tokens: n("cacheWriteInputTokens"),
            reported_cost_usd: None,
            last_prompt_tokens: 0,
        },
        reasoning,
    })
}

/// Abort a turn: answer dangling tool_use blocks with synthetic results so the history stays
/// valid for the next Converse call, and keep the partial turn.
fn cancelled_turn(mut result: TurnResult) -> anyhow::Error {
    crate::ctl::repair_dangling(&mut result.new_messages);
    super::fail(
        result,
        KindError::new(ErrKind::Cancelled, "turn cancelled").into(),
    )
}

/// Consecutive `max_tokens` cut-offs the loop answers with a continue note before it stops.
const MAX_CUT_CONTINUES: u32 = 3;
const CUT_NOTE: &str = "[harness] the model response was cut off by the output limit; \
    continue from where it stopped.";

type Call = (String, String, Value);

/// One parsed model response.
struct Round {
    blocks: Vec<Block>,
    calls: Vec<Call>,
    text: String,
    usage: Usage,
    stop: String,
}

/// State `one_round` reads and updates across the iterations of a turn.
struct LoopState {
    history: Vec<Message>,
    reasoning: HashMap<String, Vec<Value>>,
    deferral: Option<crate::tool_search::Deferral>,
    chain: FallbackChain,
    /// The model-editable context file, when the session keeps one.
    ctx: Option<crate::ctxfile::CtxFile>,
}

/// Per-turn constants `one_round` needs.
struct RoundCtx<'a> {
    req: &'a TurnRequest,
    model: &'a str,
    effort: Option<Effort>,
    opts: &'a RequestOptions,
    registry: &'a crate::models::Registry,
    specs: &'a [ToolSpec],
    events: &'a EventTx,
}

/// Tool results of one batch; `cancelled` when the turn was cancelled while a call was running.
struct ToolRun {
    results: Vec<Block>,
    cancelled: bool,
}

/// Tools that only read, so a batch made of them can run concurrently.
const PARALLEL_SAFE: [&str; 4] = ["read_file", "grep", "glob", "list_dir"];

/// One tool call: refused when its tool is still deferred, otherwise executed under the turn's
/// cancel token. `Err` means the call was interrupted by a cancel.
async fn execute_one(
    name: &str,
    input: &Value,
    tools: &dyn ToolHost,
    ctl: &crate::ctl::TurnControl,
    deferral: &Option<crate::tool_search::Deferral>,
) -> Result<ToolOutput, crate::ctl::KindError> {
    if deferral.as_ref().is_some_and(|d| d.is_unloaded(name)) {
        return Ok(ToolOutput::err(format!(
            "tool `{name}` is deferred: call tool_search first to load it"
        )));
    }
    ctl.cancel.guard(tools.execute(name, input.clone())).await
}

/// Emit the `ToolEnd` for a finished call and build its result block.
fn finish_call(id: String, out: ToolOutput, events: &EventTx) -> Block {
    let _ = events.send(Event::ToolEnd {
        id: id.clone(),
        output: crate::computer_use::strip_images(&out.content),
        is_error: out.is_error,
    });
    Block::ToolResult {
        tool_use_id: id,
        content: out.content,
        is_error: out.is_error,
    }
}

/// Emit the `ToolEnd` for a call a cancel interrupted (or skipped).
fn cancel_call(id: String, events: &EventTx) {
    let _ = events.send(Event::ToolEnd {
        id,
        output: crate::ctl::CANCELLED_TOOL_RESULT.into(),
        is_error: true,
    });
}

/// Run an all-read-only batch concurrently. `ToolStart`s go out in call order, then after the
/// join the `ToolEnd`s in call order, so results keep `toolUse` order. A cancel stops every call;
/// results before the first interrupted call are kept.
async fn run_parallel(
    calls: Vec<Call>,
    tools: &dyn ToolHost,
    ctl: &crate::ctl::TurnControl,
    deferral: &Option<crate::tool_search::Deferral>,
    events: &EventTx,
) -> ToolRun {
    for (id, name, input) in &calls {
        let _ = events.send(Event::ToolStart {
            id: id.clone(),
            name: name.clone(),
            input: input.clone(),
        });
    }
    let outs = futures::future::join_all(
        calls
            .iter()
            .map(|(_, name, input)| execute_one(name, input, tools, ctl, deferral)),
    )
    .await;
    let mut results = Vec::new();
    let mut cancelled = false;
    for ((id, _, _), out) in calls.into_iter().zip(outs) {
        match out {
            Ok(out) if !cancelled => results.push(finish_call(id, out, events)),
            _ => {
                cancelled = true;
                cancel_call(id, events);
            }
        }
    }
    ToolRun { results, cancelled }
}

/// Execute the calls of one response, emitting paired `ToolStart` / `ToolEnd` events. A batch of
/// only read-only tools runs concurrently; anything else runs in order and stops
/// at the first call that is interrupted by a cancel.
async fn run_tool_calls(
    calls: Vec<Call>,
    tools: &dyn ToolHost,
    ctl: &crate::ctl::TurnControl,
    deferral: &mut Option<crate::tool_search::Deferral>,
    events: &EventTx,
) -> ToolRun {
    if calls.len() > 1
        && calls
            .iter()
            .all(|(_, name, _)| PARALLEL_SAFE.contains(&name.as_str()))
    {
        return run_parallel(calls, tools, ctl, deferral, events).await;
    }
    let mut results = Vec::new();
    for (id, name, input) in calls {
        let _ = events.send(Event::ToolStart {
            id: id.clone(),
            name: name.clone(),
            input: input.clone(),
        });
        let search = match deferral.as_mut() {
            Some(d) if name == crate::tool_search::TOOL_NAME => Some(d.search(&input)),
            _ => None,
        };
        let out = match search {
            Some(text) => Ok(ToolOutput::ok(text)),
            None => execute_one(&name, &input, tools, ctl, deferral).await,
        };
        match out {
            Ok(out) => results.push(finish_call(id, out, events)),
            Err(_) => {
                cancel_call(id, events);
                return ToolRun {
                    results,
                    cancelled: true,
                };
            }
        }
    }
    ToolRun {
        results,
        cancelled: false,
    }
}

/// Add a harness note to the last (user) message of the history, and to the turn's own copy of
/// it when that message was produced this turn.
fn add_note(st: &mut LoopState, result: &mut TurnResult, text: String) {
    let block = Block::Harness { text };
    if let Some(m) = st.history.last_mut() {
        m.content.push(block.clone());
    }
    if let Some(m) = result
        .new_messages
        .last_mut()
        .filter(|m| m.role == Role::User)
    {
        m.content.push(block);
    }
}

/// Make the turn's result carry the whole history once the context file changed it.
fn sync_history(result: &mut TurnResult, st: &LoopState, edited: bool) {
    if edited {
        result.replace_history = Some(st.history.clone());
    }
}

/// Reload the context file; true when an edit was adopted.
fn reload_ctx(st: &mut LoopState, result: &mut TurnResult) -> bool {
    let Some(cf) = st.ctx.as_mut() else {
        return false;
    };
    match cf.check(&mut st.history) {
        crate::ctxfile::Reload::Unchanged => false,
        crate::ctxfile::Reload::Adopted(note) => {
            add_note(st, result, note);
            true
        }
        crate::ctxfile::Reload::Rejected(note) => {
            add_note(st, result, note);
            false
        }
    }
}

impl BedrockBackend {
    /// One model call: build the request, run it through the fallback chain, parse the reply and
    /// emit its reasoning, text and usage events.
    async fn one_round(&self, cx: &RoundCtx<'_>, st: &mut LoopState) -> Result<Round> {
        let LoopState {
            history,
            reasoning,
            deferral,
            chain,
            ..
        } = st;
        let no_reasoning = HashMap::new();
        let build = |m: &str| {
            let mo = RequestOptions {
                effort: cx.effort,
                cache: self.prompt_cache,
                info: if m == cx.model {
                    cx.opts.info.clone()
                } else {
                    cx.registry.resolve(m, &self.region).info
                },
            };
            // Reasoning signatures only replay to the model that produced them.
            let r = if m == cx.model {
                &*reasoning
            } else {
                &no_reasoning
            };
            match deferral.as_ref() {
                Some(d) => build_request_with(
                    &format!("{}{}", cx.req.system, d.system_note()),
                    history,
                    &d.active(cx.specs),
                    self.max_tokens,
                    &mo,
                    r,
                ),
                None => {
                    build_request_with(&cx.req.system, history, cx.specs, self.max_tokens, &mo, r)
                }
            }
        };
        let (raw, streamed) = self
            .converse_chain(chain, &build, cx.events, &cx.req.ctl)
            .await?;
        let parsed = parse_response(&raw)?;
        if !parsed.reasoning.is_empty() {
            if let Some(id) = parsed.blocks.iter().find_map(|b| match b {
                Block::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            }) {
                reasoning.insert(id, parsed.reasoning.clone());
            }
        }
        // A streamed response already emitted its text/reasoning deltas live.
        for r in parsed.reasoning.iter().filter(|_| !streamed) {
            if let Some(t) = r
                .pointer("/reasoningContent/reasoningText/text")
                .and_then(|t| t.as_str())
            {
                let _ = cx.events.send(Event::Thinking(t.to_string()));
            }
        }
        let _ = cx.events.send(Event::Usage(parsed.usage.clone()));
        let mut text = String::new();
        for b in &parsed.blocks {
            if let Block::Text { text: t } = b {
                text.push_str(t);
                if !streamed {
                    let _ = cx.events.send(Event::Text(t.clone()));
                }
            }
        }
        let calls = parsed
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::ToolUse { id, name, input } => {
                    Some((id.clone(), name.clone(), input.clone()))
                }
                _ => None,
            })
            .collect();
        Ok(Round {
            blocks: parsed.blocks,
            calls,
            text,
            usage: parsed.usage,
            stop: parsed.stop_reason,
        })
    }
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
        let asked = req
            .model
            .clone()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| self.default_model.clone());
        let registry = crate::models::Registry::load();
        let resolved = registry.resolve(&asked, &self.region);
        let model = resolved.id.clone();
        // A per-request effort (session pin / agent / config) beats the backend's env default.
        let effort_now = match req.ctl.effort.as_deref() {
            Some(v) => Effort::parse(v).ok().flatten(),
            None => self.effort,
        };
        let opts = RequestOptions {
            effort: effort_now,
            cache: self.prompt_cache,
            info: resolved.info.clone(),
        };
        let fallbacks: Vec<String> = req
            .ctl
            .fallback_models
            .iter()
            .map(|f| registry.resolve(f, &self.region).id)
            .collect();
        if effort_now.is_some() && opts.info.as_ref().is_some_and(|i| !i.supports_effort()) {
            let _ = events.send(Event::Notice(format!(
                "model {model} takes no reasoning effort; ignoring"
            )));
        }
        // A cost cap needs a price; without one it is ignored (said once).
        let mut max_cost = req.ctl.max_cost_usd.filter(|c| *c > 0.0);
        if max_cost.is_some() && crate::usage::price(&Usage::default(), Some(&model)).is_none() {
            let _ = events.send(Event::Notice(format!(
                "max_cost_usd ignored: no price known for model {model}"
            )));
            max_cost = None;
        }
        let specs = tools.specs();
        let mut st = LoopState {
            history: req.messages.clone(),
            reasoning: HashMap::new(),
            deferral: crate::tool_search::Deferral::plan(&specs, &req.ctl.tool_search),
            chain: FallbackChain::new(&model, &fallbacks),
            ctx: req.ctl.ctx_file.clone().map(crate::ctxfile::CtxFile::new),
        };
        if let Some(cf) = st.ctx.as_mut() {
            cf.save(&st.history);
        }
        // True once the model's edit of the context file changed the history: the turn then
        // saves the whole history instead of appending its messages.
        let mut edited = false;
        let cx = RoundCtx {
            req: &req,
            model: &model,
            effort: effort_now,
            opts: &opts,
            registry: &registry,
            specs: &specs,
            events: &events,
        };
        let window = crate::usage::context_window(&model);
        let mut result = TurnResult::default();
        let mut finished = false;
        let mut cuts = 0u32;
        let started = std::time::Instant::now();
        let base_usage = req.ctl.spent_usage.clone();
        // Text of the rounds cut off by max_tokens, which the continuation's text follows.
        let mut cut_prefix = String::new();
        for iter in (req.ctl.spent_iterations + 1)..=req.max_iterations.max(1) {
            result.iterations = iter;
            if req.ctl.cancel.is_cancelled() {
                sync_history(&mut result, &st, edited);
                return Err(cancelled_turn(result));
            }
            edited |= reload_ctx(&mut st, &mut result);
            if let Some(cap) = max_cost {
                let mut total = base_usage.clone();
                total.add(&result.usage);
                let spent = crate::usage::price(&total, Some(&model)).unwrap_or(0.0);
                if spent >= cap {
                    result.stop_reason = Some("max_cost".into());
                    let _ = events.send(Event::Notice(format!(
                        "stopped: reached max_cost_usd (${spent:.2} of ${cap:.2})"
                    )));
                    if result.text.is_empty() {
                        result.text =
                            format!("(stopped at ${spent:.2}, over max_cost_usd ${cap:.2})");
                    }
                    finished = true;
                    break;
                }
            }
            let round = match self.one_round(&cx, &mut st).await {
                Ok(r) => {
                    if let Some(cf) = st.ctx.as_mut() {
                        cf.succeeded();
                    }
                    r
                }
                Err(e) => {
                    // A 400 while an edit of the context file is pending: go back to the
                    // context the API last accepted and try again.
                    let bad_request = e
                        .downcast_ref::<BedrockError>()
                        .is_some_and(|b| b.status == 400);
                    let note = st
                        .ctx
                        .as_mut()
                        .filter(|_| bad_request)
                        .and_then(|cf| cf.revert(&mut st.history));
                    if let Some(note) = note {
                        edited = true;
                        add_note(&mut st, &mut result, note);
                        if let Some(cf) = st.ctx.as_mut() {
                            cf.save(&st.history);
                        }
                        continue;
                    }
                    sync_history(&mut result, &st, edited);
                    return Err(super::fail(result, e));
                }
            };
            result.usage.add(&round.usage);
            let used = round.usage.prompt_tokens();
            let _ = events.send(Event::Context {
                used,
                window,
                pct: crate::usage::context_pct(used, window),
            });
            // A toolUse that will not be answered (e.g. max_tokens truncation) must not enter the
            // history, or every later Converse call is rejected.
            let continues = round.stop == "tool_use" && !round.calls.is_empty();
            let mut kept = round.blocks.clone();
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
            st.history.push(assistant.clone());
            result.new_messages.push(assistant);
            if !round.text.is_empty() {
                result.text = format!("{cut_prefix}{}", round.text);
            }

            if super::is_refusal_stop(&round.stop) {
                // Nothing the model said under a refusal is worth keeping in the history.
                result.new_messages.pop();
                st.history.pop();
                sync_history(&mut result, &st, edited);
                return Err(super::fail(
                    result,
                    anyhow::Error::new(super::Refusal(round.stop.clone())),
                ));
            }

            let mut next = Vec::new();
            if continues {
                cuts = 0;
                cut_prefix.clear();
                let run =
                    run_tool_calls(round.calls, &*tools, &req.ctl, &mut st.deferral, &events).await;
                if let Some(d) = &st.deferral {
                    result.loaded_tools = d.loaded_sorted();
                }
                if run.cancelled {
                    // Keep the results already produced; repair fills in the rest.
                    if !run.results.is_empty() {
                        let um = Message {
                            role: Role::User,
                            content: run.results,
                        };
                        st.history.push(um.clone());
                        result.new_messages.push(um);
                    }
                    sync_history(&mut result, &st, edited);
                    return Err(cancelled_turn(result));
                }
                next = run.results;
            } else if round.stop == "max_tokens" && cuts < MAX_CUT_CONTINUES {
                cuts += 1;
                cut_prefix.push_str(&round.text);
                let _ = events.send(Event::Notice(format!(
                    "model output truncated (max_tokens); continuing ({cuts}/{MAX_CUT_CONTINUES})"
                )));
                next.push(Block::Harness {
                    text: CUT_NOTE.into(),
                });
            } else {
                if round.stop == "max_tokens" {
                    let _ =
                        events.send(Event::Notice("model output truncated (max_tokens)".into()));
                }
                result.stop_reason = Some(round.stop);
                finished = true;
                break;
            }
            // Steering messages cut into the turn: delivered with the tool results.
            for t in req.ctl.steer.drain() {
                next.push(Block::Text {
                    text: format!("[steer from the user, mid-turn]\n{t}"),
                });
            }
            let um = Message {
                role: Role::User,
                content: next,
            };
            st.history.push(um.clone());
            result.new_messages.push(um);
            // The tools may have edited the context file.
            edited |= reload_ctx(&mut st, &mut result);
            // Tell the model where it stands. The meter is persisted: dropping it later would
            // change the prefix.
            {
                let ru = &round.usage;
                let prompt = ru.prompt_tokens();
                let mut total = base_usage.clone();
                total.add(&result.usage);
                let tot = &total;
                let line = crate::usage::meter_line(&crate::usage::Meter {
                    iter,
                    max_iter: req.max_iterations.max(1),
                    context: prompt,
                    window,
                    cached_pct: (ru.cache_read_tokens * 100)
                        .checked_div(prompt)
                        .unwrap_or(0),
                    input: tot.input_tokens + tot.cache_read_tokens + tot.cache_write_tokens,
                    output: tot.output_tokens,
                    cost: crate::usage::price(tot, Some(&model)),
                    cap: max_cost,
                    elapsed_secs: started.elapsed().as_secs_f64(),
                });
                let block = Block::Harness { text: line };
                for m in [st.history.last_mut(), result.new_messages.last_mut()]
                    .into_iter()
                    .flatten()
                {
                    m.content.push(block.clone());
                }
            }
            if let Some(cf) = st.ctx.as_mut() {
                cf.save(&st.history);
            }
        }

        if !finished {
            result.stop_reason = Some("max_iterations".into());
            let _ = events.send(Event::Notice(format!(
                "stopped: reached max_iterations ({})",
                req.max_iterations
            )));
            if result.text.is_empty() {
                result.text = format!("(stopped after {} iterations)", req.max_iterations);
            }
        }
        sync_history(&mut result, &st, edited);
        if let Some(cf) = st.ctx.as_mut() {
            cf.save(&st.history);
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
            system: "sys".into(),
            messages: vec![Message::user_text("hi")],
            model: Some("us.anthropic.m-v1:0".into()),
            cwd: ".".into(),
            max_iterations: max,
            env: vec![],
            // The test host's `echo` tool stays advertised; everything else is deferred.
            ctl: crate::ctl::TurnControl {
                tool_search: crate::tool_search::Settings {
                    extra: vec!["echo".into()],
                    ..Default::default()
                },
                ..Default::default()
            },
        }
    }
    fn backend(url: &str) -> BedrockBackend {
        BedrockBackend::new("us-east-1", "m")
            .with_streaming(false)
            .with_endpoint(url)
            .with_auth(Auth::Bearer("TOK".into()))
            .with_retry(3, Duration::from_millis(5))
            .with_min_tokens_per_sec(1e12)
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
    fn response_parsing_reads_cache_usage() {
        let v = json!({"output":{"message":{"role":"assistant","content":[{"text":"hi"}]}},
            "stopReason":"end_turn",
            "usage":{"inputTokens":3,"outputTokens":4,"cacheReadInputTokens":100,"cacheWriteInputTokens":50}});
        let p = parse_response(&v).unwrap();
        assert_eq!(p.usage.cache_read_tokens, 100);
        assert_eq!(p.usage.cache_write_tokens, 50);
        assert_eq!(p.usage.input_tokens, 3);
    }

    #[test]
    fn response_parsing() {
        let p = parse_response(&serde_json::from_str(&tool_use_resp()).unwrap()).unwrap();
        assert_eq!(p.stop_reason, "tool_use");
        assert_eq!(
            p.usage,
            Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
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
                output_tokens: 12,
                last_prompt_tokens: 20,
                ..Default::default()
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
                Event::Thinking(_) | Event::Context { .. } | Event::Stats(_) | Event::Retract => {
                    "other"
                }
            });
        }
        assert!(kinds.contains(&"notice") && kinds.contains(&"start") && kinds.contains(&"end"));
        let rs = reqs.lock().unwrap();
        assert_eq!(rs.len(), 3);
        assert!(rs[0].starts_with("POST /model/us.anthropic.m-v1%3A0/converse"));
        assert!(rs[0].to_lowercase().contains("authorization: bearer tok"));
        assert!(rs[2].contains("toolResult"));
    }

    /// A host whose `echo` tool rewrites the context file the way a model's edit would.
    struct EditTools {
        file: std::path::PathBuf,
        /// Replaces the file's text with this when set; the first user message otherwise.
        raw: Option<String>,
    }
    #[async_trait]
    impl ToolHost for EditTools {
        fn specs(&self) -> Vec<ToolSpec> {
            Tools(AtomicUsize::new(0)).specs()
        }
        async fn execute(&self, _name: &str, _input: Value) -> ToolOutput {
            let text = match &self.raw {
                Some(r) => r.clone(),
                None => {
                    let mut v: Value =
                        serde_json::from_str(&std::fs::read_to_string(&self.file).unwrap())
                            .unwrap();
                    v["messages"][0]["content"][0]["text"] = json!("SUMMARY-OF-THE-ASK");
                    v.to_string()
                }
            };
            std::fs::write(&self.file, text).unwrap();
            ToolOutput::ok("edited")
        }
    }

    fn ctx_req(file: &std::path::Path) -> TurnRequest {
        let mut r = req(6);
        r.messages = vec![Message::user_text("ORIGINAL-ASK")];
        r.ctl.ctx_file = Some(file.to_path_buf());
        r
    }

    #[tokio::test]
    async fn a_context_file_edit_is_adopted_keeps_the_tool_result_and_is_saved() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("ctx/context.json");
        let (url, reqs) = mock(vec![(200, tool_use_resp()), (200, end_resp("done"))]).await;
        let tools = Arc::new(EditTools {
            file: file.clone(),
            raw: None,
        });
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let r = backend(&url)
            .run_turn(ctx_req(&file), tools, tx)
            .await
            .unwrap();
        let rs = reqs.lock().unwrap();
        assert!(rs[0].contains("ORIGINAL-ASK"));
        assert!(rs[1].contains("SUMMARY-OF-THE-ASK") && !rs[1].contains("ORIGINAL-ASK"));
        assert!(
            rs[1].contains("toolResult") && rs[1].contains("edited"),
            "{}",
            rs[1]
        );
        assert!(rs[1].contains("context file edited:"));
        let h = r.replace_history.expect("the adopted history is saved");
        assert_eq!(h[0].text(), "SUMMARY-OF-THE-ASK");
        assert_eq!(h.last().unwrap().text(), "done");
        // the file ends in step with the history
        assert!(std::fs::read_to_string(&file)
            .unwrap()
            .contains("SUMMARY-OF-THE-ASK"));
    }

    #[tokio::test]
    async fn an_invalid_context_file_edit_is_ignored_with_a_note() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("ctx/context.json");
        let (url, reqs) = mock(vec![(200, tool_use_resp()), (200, end_resp("done"))]).await;
        let tools = Arc::new(EditTools {
            file: file.clone(),
            raw: Some("{ broken".into()),
        });
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let r = backend(&url)
            .run_turn(ctx_req(&file), tools, tx)
            .await
            .unwrap();
        let rs = reqs.lock().unwrap();
        assert!(rs[1].contains("ORIGINAL-ASK"));
        assert!(rs[1].contains("context file edit ignored"), "{}", rs[1]);
        assert!(r.replace_history.is_none());
        assert!(std::fs::read_to_string(&file)
            .unwrap()
            .contains("ORIGINAL-ASK"));
    }

    #[tokio::test]
    async fn a_400_after_a_context_file_edit_reverts_to_the_last_good_context() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("ctx/context.json");
        let (url, reqs) = mock(vec![
            (200, tool_use_resp()),
            (400, r#"{"message":"bad"}"#.into()),
            (200, end_resp("done")),
        ])
        .await;
        let tools = Arc::new(EditTools {
            file: file.clone(),
            raw: None,
        });
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let r = backend(&url)
            .run_turn(ctx_req(&file), tools, tx)
            .await
            .unwrap();
        let rs = reqs.lock().unwrap();
        assert_eq!(rs.len(), 3);
        assert!(rs[1].contains("SUMMARY-OF-THE-ASK"));
        assert!(rs[2].contains("ORIGINAL-ASK") && !rs[2].contains("SUMMARY-OF-THE-ASK"));
        assert!(rs[2].contains("reverted"), "{}", rs[2]);
        assert!(rs[2].contains("toolResult"), "the tool round is kept");
        assert_eq!(r.text, "done");
        assert_eq!(r.replace_history.unwrap()[0].text(), "ORIGINAL-ASK");
    }

    #[tokio::test]
    async fn a_400_without_a_pending_edit_is_a_plain_error() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("ctx/context.json");
        let (url, _reqs) = mock(vec![(400, r#"{"message":"bad"}"#.into())]).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = backend(&url)
            .run_turn(ctx_req(&file), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("HTTP 400"), "{e}");
    }

    struct McpTools(AtomicUsize);
    #[async_trait]
    impl ToolHost for McpTools {
        fn specs(&self) -> Vec<ToolSpec> {
            ["echo", "mcp__s__alpha", "mcp__s__beta"]
                .iter()
                .map(|n| ToolSpec {
                    name: (*n).into(),
                    description: format!("{n} tool"),
                    input_schema: json!({"type":"object"}),
                })
                .collect()
        }
        async fn execute(&self, name: &str, _input: Value) -> ToolOutput {
            self.0.fetch_add(1, Ordering::SeqCst);
            ToolOutput::ok(format!("ran {name}"))
        }
    }

    fn call(id: &str, name: &str, input: Value) -> String {
        json!({"output":{"message":{"role":"assistant","content":[
            {"toolUse":{"toolUseId":id,"name":name,"input":input}}]}},
            "stopReason":"tool_use","usage":{"inputTokens":1,"outputTokens":1}})
        .to_string()
    }

    #[tokio::test]
    async fn lazy_tools_load_through_tool_search() {
        let (url, reqs) = mock(vec![
            (200, call("a", "mcp__s__alpha", json!({}))),
            (200, call("b", "tool_search", json!({"query": "alpha"}))),
            (200, call("c", "mcp__s__alpha", json!({}))),
            (200, end_resp("done")),
        ])
        .await;
        let be = backend(&url);
        let tools = Arc::new(McpTools(AtomicUsize::new(0)));
        let r = req(8);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let out = be.run_turn(r, tools.clone(), tx).await.unwrap();
        assert_eq!(out.text, "done");
        // The unloaded call is refused without reaching the host; only the loaded one runs.
        assert_eq!(tools.0.load(Ordering::SeqCst), 1);
        let rs = reqs.lock().unwrap();
        let tool_names = |i: usize| -> Vec<String> {
            let body = &rs[i][rs[i].find("\r\n\r\n").unwrap() + 4..];
            let v: Value = serde_json::from_str(body).unwrap();
            v["toolConfig"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["toolSpec"]["name"].as_str().map(String::from))
                .collect()
        };
        assert_eq!(tool_names(0), ["echo", "tool_search"]);
        assert!(rs[0].contains("mcp__s__alpha, mcp__s__beta"));
        assert_eq!(tool_names(3), ["echo", "mcp__s__alpha", "tool_search"]);
        assert!(rs[1].contains("call tool_search first"));
    }

    struct PackTools(AtomicUsize);
    #[async_trait]
    impl ToolHost for PackTools {
        fn specs(&self) -> Vec<ToolSpec> {
            let mut v = crate::tools::builtin::builtin_specs();
            for n in [
                "spawn_run",
                "cron_add",
                "cron_list",
                "notify",
                "artifact_get",
            ] {
                v.push(ToolSpec {
                    name: n.into(),
                    description: format!("{n} tool"),
                    input_schema: json!({"type":"object"}),
                });
            }
            v
        }
        async fn execute(&self, name: &str, _input: Value) -> ToolOutput {
            self.0.fetch_add(1, Ordering::SeqCst);
            ToolOutput::ok(format!("ran {name}"))
        }
    }

    #[tokio::test]
    async fn deferred_tools_load_one_at_a_time_and_the_array_then_stays_stable() {
        let (url, reqs) = mock(vec![
            (200, call("a", "cron_add", json!({}))),
            (
                200,
                call("b", "tool_search", json!({"query": "select:cron_add"})),
            ),
            (200, call("c", "cron_add", json!({}))),
            (200, end_resp("done")),
        ])
        .await;
        let be = backend(&url);
        let tools = Arc::new(PackTools(AtomicUsize::new(0)));
        let mut r = req(8);
        r.system = "sys".into();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let out = be.run_turn(r, tools.clone(), tx).await.unwrap();
        assert_eq!(out.text, "done");
        assert_eq!(out.loaded_tools, ["cron_add"]);
        // Only the post-load call reached the host.
        assert_eq!(tools.0.load(Ordering::SeqCst), 1);
        let rs = reqs.lock().unwrap();
        let body = |i: usize| -> Value {
            serde_json::from_str(&rs[i][rs[i].find("\r\n\r\n").unwrap() + 4..]).unwrap()
        };
        let names = |i: usize| -> Vec<String> {
            body(i)["toolConfig"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["toolSpec"]["name"].as_str().map(String::from))
                .collect()
        };
        assert!(names(0).len() <= 10, "{:?}", names(0));
        assert!(!names(0).contains(&"cron_add".to_string()));
        assert!(rs[1].contains("call tool_search first"));
        assert_eq!(names(1), names(0));
        assert!(names(2).contains(&"cron_add".to_string()));
        assert_eq!(names(3), names(2));
        // The system block (with the pack index) never changes.
        assert_eq!(body(0)["system"], body(3)["system"]);
        assert!(rs[0].contains("cron: cron_add, cron_list"));
    }

    #[tokio::test]
    async fn a_turn_starts_with_the_sessions_sticky_loads() {
        let (url, reqs) = mock(vec![(200, end_resp("done"))]).await;
        let be = backend(&url);
        let mut r = req(8);
        r.ctl.tool_search = crate::tool_search::Settings {
            extra: vec!["notify".into()],
            loaded: vec!["artifact_get".into()],
            ..Default::default()
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        be.run_turn(r, Arc::new(PackTools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        let rs = reqs.lock().unwrap();
        for n in ["artifact_get", "\"notify\""] {
            assert!(rs[0].contains(n), "{n}");
        }
        assert!(!rs[0].contains("\"name\":\"cron_add\""));
    }

    #[tokio::test]
    async fn steer_message_rides_with_tool_results() {
        let (url, reqs) = mock(vec![(200, tool_use_resp()), (200, end_resp("done"))]).await;
        let be = backend(&url);
        let tools = Arc::new(Tools(AtomicUsize::new(0)));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let r = req(5);
        r.ctl.steer.push("actually use the other file");
        let out = be.run_turn(r, tools, tx).await.unwrap();
        assert_eq!(out.text, "done");
        let rs = reqs.lock().unwrap();
        assert!(rs[1].contains("toolResult") && rs[1].contains("actually use the other file"));
        assert!(!rs[0].contains("actually use the other file"));
    }

    fn meters(msgs: &[Message]) -> usize {
        msgs.iter()
            .flat_map(|m| m.content.iter())
            .filter(|b| matches!(b, Block::Harness { text } if text.starts_with("[meter]")))
            .count()
    }

    #[tokio::test]
    async fn meter_rides_with_tool_results_but_never_on_the_final_reply() {
        let (url, reqs) = mock(vec![(200, tool_use_resp()), (200, end_resp("done"))]).await;
        let be = backend(&url);
        let tools = Arc::new(Tools(AtomicUsize::new(0)));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let out = be.run_turn(req(5), tools, tx).await.unwrap();
        let rs = reqs.lock().unwrap();
        assert!(rs[1].contains("[meter] iter 1/5"), "{}", rs[1]);
        assert!(!rs[0].contains("[meter]"));
        assert_eq!(meters(&out.new_messages), 1);
        let last = out.new_messages.last().unwrap();
        assert_eq!(last.role, Role::Assistant);
        assert_eq!(meters(std::slice::from_ref(last)), 0);
        assert!(out.replace_history.is_none());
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

    fn big_tool_use() -> String {
        json!({"output":{"message":{"role":"assistant","content":[
            {"toolUse":{"toolUseId":"t1","name":"echo","input":{"x":1}}}]}},
            "stopReason":"tool_use","usage":{"inputTokens":1_000_000,"outputTokens":0}})
        .to_string()
    }
    fn cut_resp(with_tool: bool) -> String {
        let mut c = vec![json!({"text":"part"})];
        if with_tool {
            c.push(json!({"toolUse":{"toolUseId":"cut","name":"echo","input":{}}}));
        }
        json!({"output":{"message":{"role":"assistant","content":c}},
            "stopReason":"max_tokens","usage":{"inputTokens":1,"outputTokens":1}})
        .to_string()
    }
    fn notices(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Event>) -> Vec<String> {
        let mut v = Vec::new();
        while let Ok(e) = rx.try_recv() {
            if let Event::Notice(n) = e {
                v.push(n);
            }
        }
        v
    }

    #[tokio::test]
    async fn loop_stops_at_max_cost_with_a_priced_model() {
        let (url, reqs) = mock(vec![(200, big_tool_use()), (200, big_tool_use())]).await;
        let tools = Arc::new(Tools(AtomicUsize::new(0)));
        let mut r = req(10);
        r.model = Some("us.anthropic.claude-sonnet-4-v1:0".into());
        r.ctl.max_cost_usd = Some(2.5); // one round of 1M input tokens costs $3
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out = backend(&url).run_turn(r, tools.clone(), tx).await.unwrap();
        assert_eq!(out.stop_reason.as_deref(), Some("max_cost"));
        assert_eq!(reqs.lock().unwrap().len(), 1);
        assert_eq!(tools.0.load(Ordering::SeqCst), 1);
        assert!(out.text.contains("max_cost_usd"), "{}", out.text);
        // History ends on the tool results: valid to continue from.
        assert_eq!(out.new_messages.last().unwrap().role, Role::User);
        assert!(notices(&mut rx).iter().any(|n| n.contains("max_cost_usd")));
    }

    #[tokio::test]
    async fn max_cost_is_ignored_with_one_notice_when_unpriced() {
        let (url, _r) = mock(vec![(200, big_tool_use()), (200, end_resp("done"))]).await;
        let mut r = req(10);
        r.ctl.max_cost_usd = Some(0.01);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out = backend(&url)
            .run_turn(r, Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        assert_eq!(out.text, "done");
        assert_eq!(out.stop_reason.as_deref(), Some("end_turn"));
        let n = notices(&mut rx);
        assert_eq!(n.iter().filter(|n| n.contains("max_cost_usd")).count(), 1);
    }

    #[tokio::test]
    async fn max_tokens_continues_three_times_then_stops() {
        let (url, reqs) = mock(vec![
            (200, cut_resp(true)),
            (200, cut_resp(false)),
            (200, cut_resp(false)),
            (200, cut_resp(false)),
            (200, end_resp("never")),
        ])
        .await;
        let tools = Arc::new(Tools(AtomicUsize::new(0)));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let out = backend(&url)
            .run_turn(req(10), tools.clone(), tx)
            .await
            .unwrap();
        assert_eq!(out.stop_reason.as_deref(), Some("max_tokens"));
        // every cut fragment is kept, not just the last round's
        assert_eq!(out.text, "part".repeat(4));
        assert_eq!(tools.0.load(Ordering::SeqCst), 0);
        let rs = reqs.lock().unwrap();
        assert_eq!(rs.len(), 4);
        // The truncated toolUse never reaches the history; the continue note does.
        assert!(!rs[1].contains("toolUse") && rs[1].contains("[harness] the model response"));
        assert_eq!(out.new_messages.len(), 7);
        for pair in out.new_messages.windows(2) {
            assert_ne!(pair[0].role, pair[1].role);
        }
    }

    #[tokio::test]
    async fn max_tokens_streak_resets_after_a_tool_round() {
        let (url, reqs) = mock(vec![
            (200, cut_resp(false)),
            (200, cut_resp(false)),
            (200, tool_use_resp()),
            (200, cut_resp(false)),
            (200, cut_resp(false)),
            (200, end_resp("done")),
        ])
        .await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let out = backend(&url)
            .run_turn(req(10), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        assert_eq!(out.text, "partpartdone");
        assert_eq!(reqs.lock().unwrap().len(), 6);
    }

    #[tokio::test]
    async fn spend_and_iterations_carry_across_retries_of_one_turn() {
        let (url, reqs) = mock(vec![(200, end_resp("never"))]).await;
        let mut r = req(10);
        r.model = Some("us.anthropic.claude-sonnet-4-v1:0".into());
        r.ctl.max_cost_usd = Some(2.5);
        // an earlier attempt of this turn already spent $3
        r.ctl.spent_usage = Usage {
            input_tokens: 1_000_000,
            ..Usage::default()
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let out = backend(&url)
            .run_turn(r, Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        assert_eq!(out.stop_reason.as_deref(), Some("max_cost"));
        assert!(reqs.lock().unwrap().is_empty());
        // the iteration budget is shared the same way
        let (url, reqs) = mock(vec![(200, end_resp("never"))]).await;
        let mut r = req(3);
        r.ctl.spent_iterations = 3;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let out = backend(&url)
            .run_turn(r, Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        assert_eq!(out.stop_reason.as_deref(), Some("max_iterations"));
        assert!(reqs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn tool_start_and_end_ids_pair_even_when_cancelled() {
        let ids = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<Event>| {
            let (mut starts, mut ends) = (vec![], vec![]);
            while let Ok(e) = rx.try_recv() {
                match e {
                    Event::ToolStart { id, .. } => starts.push(id),
                    Event::ToolEnd { id, .. } => ends.push(id),
                    _ => {}
                }
            }
            (starts, ends)
        };
        let (url, _r) = mock(vec![(200, tool_use_resp()), (200, end_resp("ok"))]).await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        backend(&url)
            .run_turn(req(5), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        let (s, e) = ids(&mut rx);
        assert_eq!((s, e), (vec!["t1".to_string()], vec!["t1".to_string()]));

        let (url, _r) = mock(vec![(200, tool_use_resp())]).await;
        let tok = CancelToken::new();
        let mut r = req(5);
        r.ctl.cancel = tok.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let err = backend(&url)
            .run_turn(r, Arc::new(CancelInTool(tok)), tx)
            .await
            .unwrap_err();
        let (s, e) = ids(&mut rx);
        assert_eq!(s, e);
        assert_eq!(s.len(), 1);
        // No toolUse is left without its toolResult.
        let tf = err.downcast_ref::<crate::backend::TurnFailed>().unwrap();
        let body = build_request("s", &tf.partial.new_messages, &[], 10).to_string();
        assert_eq!(body.matches("\"toolUse\"").count(), 1);
        assert_eq!(body.matches("\"toolResult\"").count(), 1);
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

    // ---- model fallback / typed errors / cancel ----
    use crate::ctl::{classify, CancelToken, ErrKind};

    fn err503() -> (u16, String) {
        (503, r#"{"message":"Service unavailable"}"#.into())
    }
    fn fb_backend(url: &str) -> BedrockBackend {
        backend(url).with_retry(1, Duration::from_millis(2))
    }
    fn fb_req(fallbacks: &[&str]) -> TurnRequest {
        let mut r = req(5);
        r.ctl.fallback_models = fallbacks.iter().map(|s| s.to_string()).collect();
        r
    }

    #[tokio::test]
    async fn falls_back_after_retry_budget_and_stays_sticky() {
        let (url, reqs) = mock(vec![
            err503(),
            err503(),
            (200, tool_use_resp()),
            (200, end_resp("done")),
        ])
        .await;
        let tools = Arc::new(Tools(AtomicUsize::new(0)));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let r = fb_backend(&url)
            .run_turn(fb_req(&["fb-model", "m2"]), tools, tx)
            .await
            .unwrap();
        assert_eq!(r.text, "done");
        let rs = reqs.lock().unwrap();
        assert_eq!(rs.len(), 4);
        assert!(rs[0].starts_with("POST /model/us.anthropic.m-v1%3A0/converse"));
        assert!(rs[1].starts_with("POST /model/us.anthropic.m-v1%3A0/converse"));
        assert!(rs[2].starts_with("POST /model/fb-model/converse"));
        assert!(rs[3].starts_with("POST /model/fb-model/converse"), "sticky");
        let mut notes = vec![];
        while let Ok(e) = rx.try_recv() {
            if let Event::Notice(n) = e {
                notes.push(n);
            }
        }
        assert!(notes.iter().any(|n| n.contains("falling back to fb-model")));
    }

    #[test]
    fn max_effort_thinking_never_exceeds_model_output_cap() {
        for m in ["opus-4.1", "opus-4", "sonnet-4.5"] {
            let o = opts_for(m, Some(Effort::Max), false);
            let b = build_request_with(
                "",
                &[Message::user_text("hi")],
                &[],
                8192,
                &o,
                &HashMap::new(),
            );
            let mt = b["inferenceConfig"]["maxTokens"].as_u64().unwrap();
            let budget = b["additionalModelRequestFields"]["thinking"]["budget_tokens"]
                .as_u64()
                .unwrap();
            assert!(mt <= o.info.as_ref().unwrap().max_output as u64, "{m}");
            assert!(budget < mt, "{m}");
        }
    }

    #[tokio::test]
    async fn fallback_aliases_resolve_and_body_is_rebuilt_per_model() {
        let (url, reqs) = mock(vec![err503(), err503(), (200, end_resp("done"))]).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut be = fb_backend(&url);
        be.effort = Some(Effort::High);
        let mut r = fb_req(&["haiku-3.5"]);
        r.model = Some("sonnet-4.5".into());
        let res = be
            .run_turn(r, Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        assert_eq!(res.text, "done");
        let rs = reqs.lock().unwrap();
        assert!(rs[0].contains("\"thinking\""), "primary carries thinking");
        assert!(
            rs[2].starts_with("POST /model/us.anthropic.claude-3-5-haiku-20241022-v1%3A0/converse"),
            "{}",
            rs[2].lines().next().unwrap()
        );
        assert!(
            !rs[2].contains("\"thinking\""),
            "fallback must not carry thinking"
        );
    }

    #[tokio::test]
    async fn auth_and_overflow_never_fall_back() {
        let (url, reqs) = mock(vec![(403, r#"{"message":"AccessDeniedException"}"#.into())]).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = fb_backend(&url)
            .run_turn(fb_req(&["fb"]), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert_eq!(classify(&e), ErrKind::Auth);
        assert_eq!(reqs.lock().unwrap().len(), 1);

        let (url, reqs) = mock(vec![(
            400,
            r#"{"message":"ValidationException: Input is too long for requested model"}"#.into(),
        )])
        .await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = fb_backend(&url)
            .run_turn(fb_req(&["fb"]), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert_eq!(classify(&e), ErrKind::ContextOverflow);
        assert_eq!(reqs.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn chain_exhaustion_reports_models_tried() {
        let (url, reqs) = mock(vec![err503(), err503(), err503(), err503()]).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = fb_backend(&url)
            .run_turn(fb_req(&["fb"]), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert_eq!(classify(&e), ErrKind::Overload);
        let msg = format!("{e:#}");
        assert!(msg.contains("fallback chain exhausted"), "{msg}");
        assert!(msg.contains("fb"), "{msg}");
        assert_eq!(reqs.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn no_fallback_without_chain() {
        let (url, reqs) = mock(vec![err503(), err503()]).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = fb_backend(&url)
            .run_turn(req(5), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert_eq!(classify(&e), ErrKind::Overload);
        assert_eq!(reqs.lock().unwrap().len(), 2);
    }

    struct CancelInTool(CancelToken);
    #[async_trait]
    impl ToolHost for CancelInTool {
        fn specs(&self) -> Vec<ToolSpec> {
            vec![]
        }
        async fn execute(&self, _n: &str, _i: Value) -> ToolOutput {
            self.0.cancel();
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    /// Read-only tool host whose calls take `delay` each and record peak concurrency.
    struct SlowReads {
        delay: Duration,
        live: AtomicUsize,
        peak: AtomicUsize,
    }
    #[async_trait]
    impl ToolHost for SlowReads {
        fn specs(&self) -> Vec<ToolSpec> {
            vec![]
        }
        async fn execute(&self, name: &str, input: Value) -> ToolOutput {
            let n = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(n, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.live.fetch_sub(1, Ordering::SeqCst);
            ToolOutput::ok(format!("{name}:{}", input["x"]))
        }
    }
    fn slow(ms: u64) -> SlowReads {
        SlowReads {
            delay: Duration::from_millis(ms),
            live: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        }
    }
    fn batch(names: &[&str]) -> Vec<Call> {
        names
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("t{i}"), n.to_string(), json!({"x": i})))
            .collect()
    }

    #[tokio::test]
    async fn read_only_batch_runs_concurrently_in_order() {
        let host = slow(200);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let t0 = std::time::Instant::now();
        let run = run_tool_calls(
            batch(&["read_file", "grep", "glob"]),
            &host,
            &Default::default(),
            &mut None,
            &tx,
        )
        .await;
        assert!(
            t0.elapsed() < Duration::from_millis(450),
            "{:?}",
            t0.elapsed()
        );
        assert_eq!(host.peak.load(Ordering::SeqCst), 3);
        let ids: Vec<_> = run
            .results
            .iter()
            .map(|b| match b {
                Block::ToolResult { tool_use_id, .. } => tool_use_id.clone(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(ids, ["t0", "t1", "t2"]);
        drop(tx);
        let mut order = Vec::new();
        while let Ok(e) = rx.try_recv() {
            match e {
                Event::ToolStart { id, .. } => order.push(format!("start {id}")),
                Event::ToolEnd { id, .. } => order.push(format!("end {id}")),
                _ => {}
            }
        }
        assert_eq!(
            order,
            ["start t0", "start t1", "start t2", "end t0", "end t1", "end t2"]
        );
    }

    #[tokio::test]
    async fn batch_with_a_write_runs_sequentially() {
        let host = slow(20);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let run = run_tool_calls(
            batch(&["read_file", "write_file", "read_file"]),
            &host,
            &Default::default(),
            &mut None,
            &tx,
        )
        .await;
        assert_eq!(host.peak.load(Ordering::SeqCst), 1);
        assert_eq!(run.results.len(), 3);
    }

    #[tokio::test]
    async fn cancel_stops_every_parallel_call() {
        let host = slow(5000);
        let ctl = crate::ctl::TurnControl::default();
        let tok = ctl.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            tok.cancel();
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let t0 = std::time::Instant::now();
        let run = run_tool_calls(
            batch(&["read_file", "grep", "glob"]),
            &host,
            &ctl,
            &mut None,
            &tx,
        )
        .await;
        assert!(run.cancelled);
        assert!(run.results.is_empty());
        assert!(t0.elapsed() < Duration::from_secs(2));
        drop(tx);
        let mut ends = 0;
        while let Ok(e) = rx.try_recv() {
            if matches!(e, Event::ToolEnd { is_error: true, .. }) {
                ends += 1;
            }
        }
        assert_eq!(ends, 3, "every ToolStart is paired");
    }

    #[tokio::test]
    async fn cancel_mid_tool_repairs_dangling_tool_use() {
        let (url, _reqs) = mock(vec![(200, tool_use_resp())]).await;
        let tok = CancelToken::new();
        let mut r = req(5);
        r.ctl.cancel = tok.clone();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = backend(&url)
            .run_turn(r, Arc::new(CancelInTool(tok)), tx)
            .await
            .unwrap_err();
        assert_eq!(classify(&e), ErrKind::Cancelled);
        let tf = e.downcast_ref::<crate::backend::TurnFailed>().unwrap();
        assert_eq!(tf.kind, ErrKind::Cancelled);
        let m = &tf.partial.new_messages;
        assert_eq!(m.len(), 2);
        assert!(matches!(
            &m[1].content[0],
            Block::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "t1"
        ));
        // The repaired history is valid for the next request.
        let body = build_request("s", &m.clone(), &[], 10);
        assert!(body.to_string().contains("toolResult"));
    }

    #[tokio::test]
    async fn cancel_before_request_and_during_backoff() {
        let tok = CancelToken::new();
        tok.cancel();
        let mut r = req(5);
        r.ctl.cancel = tok;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = backend("http://127.0.0.1:1")
            .run_turn(r, Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert_eq!(classify(&e), ErrKind::Cancelled);

        // Cancel while sleeping in a long retry backoff.
        let (url, _r) = mock(vec![(429, r#"{"message":"slow"}"#.into())]).await;
        let tok = CancelToken::new();
        let t2 = tok.clone();
        let mut r = req(5);
        r.ctl.cancel = tok;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let be = backend(&url).with_retry(3, Duration::from_secs(30));
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            t2.cancel();
        });
        let started = std::time::Instant::now();
        let e = be
            .run_turn(r, Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert_eq!(classify(&e), ErrKind::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn idle_timeout_is_a_timeout_error_and_falls_back() {
        // Server that accepts and never answers the first call, then serves a good reply.
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (_hang, _) = l.accept().await.unwrap();
            let (mut s, _) = l.accept().await.unwrap();
            let mut tmp = [0u8; 8192];
            let _ = s.read(&mut tmp).await;
            let body = end_resp("ok");
            let resp = format!(
                "HTTP/1.1 200 X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            let _ = s.shutdown().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(_hang);
        });
        let url = format!("http://{addr}");
        let mut r = fb_req(&["fb"]);
        r.ctl.idle_timeout = Some(Duration::from_millis(100));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        // max_retries 0: the timeout exhausts the primary immediately.
        let be = backend(&url).with_retry(0, Duration::from_millis(1));
        let res = be
            .run_turn(r, Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        assert_eq!(res.text, "ok");

        let mut r = req(5);
        r.ctl.idle_timeout = Some(Duration::from_millis(100));
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let _keep = tokio::spawn(async move {
            let _c = l.accept().await;
            tokio::time::sleep(Duration::from_secs(3)).await;
        });
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = backend(&url)
            .with_retry(0, Duration::from_millis(1))
            .run_turn(r, Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert_eq!(classify(&e), ErrKind::Timeout);
    }

    fn tool(n: &str) -> ToolSpec {
        ToolSpec {
            name: n.into(),
            description: n.into(),
            input_schema: json!({"type":"object"}),
        }
    }
    fn opts_for(model: &str, e: Option<Effort>, cache: bool) -> RequestOptions {
        RequestOptions {
            effort: e,
            cache,
            info: crate::models::resolve(model, "us-east-1").info,
        }
    }
    fn n_cache_points(v: &Value) -> usize {
        v.to_string().matches("cachePoint").count()
    }

    #[test]
    fn duplicate_tool_names_are_sent_once() {
        let msgs = vec![Message::user_text("hi")];
        let o = opts_for("sonnet", None, false);
        let b = build_request_with(
            "S",
            &msgs,
            &[tool("t"), tool("u"), tool("t")],
            100,
            &o,
            &HashMap::new(),
        );
        let names: Vec<&str> = b["toolConfig"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["toolSpec"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["t", "u"]);
    }

    #[test]
    fn tools_are_sorted_builtins_first_then_by_name() {
        let msgs = vec![Message::user_text("hi")];
        let o = opts_for("sonnet", None, true);
        let names = |ts: &[ToolSpec]| -> Vec<String> {
            build_request_with("S", &msgs, ts, 100, &o, &HashMap::new())["toolConfig"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["toolSpec"]["name"].as_str().map(String::from))
                .collect()
        };
        let a = names(&[tool("zeta"), tool("read_file"), tool("alpha"), tool("bash")]);
        let b = names(&[tool("alpha"), tool("bash"), tool("zeta"), tool("read_file")]);
        assert_eq!(a, ["bash", "read_file", "alpha", "zeta"]);
        assert_eq!(a, b);
    }

    #[test]
    fn alias_tools_are_not_advertised_twice() {
        let msgs = vec![Message::user_text("hi")];
        let o = opts_for("sonnet", None, false);
        let b = build_request_with(
            "S",
            &msgs,
            &[
                tool("run_spawn"),
                tool("spawn_run"),
                tool("notify"),
                tool("send_notification"),
                tool("lonely_alias"),
            ],
            100,
            &o,
            &HashMap::new(),
        );
        let names: Vec<&str> = b["toolConfig"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["toolSpec"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["lonely_alias", "notify", "spawn_run"]);
        // An alias with no canonical counterpart in the list is still sent.
        let b = build_request_with("S", &msgs, &[tool("run_spawn")], 100, &o, &HashMap::new());
        assert_eq!(b["toolConfig"]["tools"][0]["toolSpec"]["name"], "run_spawn");
    }

    #[test]
    fn cache_points_on_system_tools_and_last_message() {
        let msgs = vec![Message::user_text("hi")];
        let o = opts_for("sonnet", None, true);
        let b = build_request_with("S", &msgs, &[tool("t")], 100, &o, &HashMap::new());
        assert_eq!(b["system"][1]["cachePoint"]["type"], "default");
        assert_eq!(b["toolConfig"]["tools"][1]["cachePoint"]["type"], "default");
        let c = b["messages"][0]["content"].as_array().unwrap();
        assert!(c.last().unwrap().get("cachePoint").is_some());
        assert_eq!(n_cache_points(&b), 3);
        // Disabled, or model without caching info: no markers.
        let off = opts_for("sonnet", None, false);
        assert_eq!(
            n_cache_points(&build_request_with(
                "S",
                &msgs,
                &[tool("t")],
                100,
                &off,
                &HashMap::new()
            )),
            0
        );
        let unknown = opts_for("us.anthropic.m-v1:0", None, true);
        assert_eq!(
            n_cache_points(&build_request_with(
                "S",
                &msgs,
                &[tool("t")],
                100,
                &unknown,
                &HashMap::new()
            )),
            0
        );
    }

    #[test]
    fn one_m_models_always_send_the_context_beta() {
        let info = crate::models::Registry::default()
            .find("opus-4.8-1m")
            .cloned();
        let o = RequestOptions {
            effort: None,
            cache: false,
            info: info.clone(),
        };
        let f = o.additional_fields().unwrap();
        assert_eq!(f["anthropic_beta"], json!(["context-1m-2025-08-07"]));
        let o = RequestOptions {
            effort: Some(Effort::High),
            cache: false,
            info,
        };
        let f = o.additional_fields().unwrap();
        assert_eq!(
            f["anthropic_beta"],
            json!(["effort-2025-11-24", "context-1m-2025-08-07"])
        );
        assert_eq!(f["output_config"]["effort"], "high");
    }

    #[test]
    fn thinking_budget_and_native_effort_fields() {
        let msgs = vec![Message::user_text("hi")];
        let b = build_request_with(
            "",
            &msgs,
            &[],
            1000,
            &opts_for("sonnet", Some(Effort::High), false),
            &HashMap::new(),
        );
        assert_eq!(
            b["additionalModelRequestFields"]["thinking"]["type"],
            "enabled"
        );
        assert_eq!(
            b["additionalModelRequestFields"]["thinking"]["budget_tokens"],
            16384
        );
        // maxTokens is lifted above the budget.
        assert!(b["inferenceConfig"]["maxTokens"].as_u64().unwrap() > 16384);
        let n = build_request_with(
            "",
            &msgs,
            &[],
            1000,
            &opts_for("opus", Some(Effort::Medium), false),
            &HashMap::new(),
        );
        assert_eq!(
            n["additionalModelRequestFields"]["output_config"]["effort"],
            "medium"
        );
        assert!(n["additionalModelRequestFields"].get("thinking").is_none());
        assert_eq!(n["inferenceConfig"]["maxTokens"], 1000);
        // Unsupported model or no effort: nothing sent.
        let h = build_request_with(
            "",
            &msgs,
            &[],
            1000,
            &opts_for("haiku-3.5", Some(Effort::High), false),
            &HashMap::new(),
        );
        assert!(h.get("additionalModelRequestFields").is_none());
        let none = build_request_with(
            "",
            &msgs,
            &[],
            1000,
            &opts_for("sonnet", None, false),
            &HashMap::new(),
        );
        assert!(none.get("additionalModelRequestFields").is_none());
    }

    #[test]
    fn reasoning_blocks_replayed_before_tool_use() {
        let msgs = vec![
            Message::user_text("go"),
            Message {
                role: Role::Assistant,
                content: vec![Block::ToolUse {
                    id: "t1".into(),
                    name: "echo".into(),
                    input: json!({}),
                }],
            },
        ];
        let mut r = HashMap::new();
        r.insert(
            "t1".to_string(),
            vec![json!({"reasoningContent":{"reasoningText":{"text":"hm","signature":"sig"}}})],
        );
        let j = messages_to_json_with(&msgs, &r);
        assert!(j[1]["content"][0].get("reasoningContent").is_some());
        assert!(j[1]["content"][1].get("toolUse").is_some());
        let p = parse_response(&json!({"output":{"message":{"content":[
            {"reasoningContent":{"reasoningText":{"text":"hm","signature":"s"}}},{"text":"x"}]}}}))
        .unwrap();
        assert_eq!(p.reasoning.len(), 1);
        assert_eq!(p.blocks.len(), 1);
    }

    #[test]
    fn failure_classification() {
        assert_eq!(classify_failure(429, ""), FailKind::Throttled);
        assert_eq!(
            classify_failure(400, r#"{"__type":"ThrottlingException"}"#),
            FailKind::Throttled
        );
        assert_eq!(classify_failure(529, "Overloaded"), FailKind::Overloaded);
        assert_eq!(classify_failure(503, ""), FailKind::Overloaded);
        assert_eq!(classify_failure(500, ""), FailKind::Transient);
        assert_eq!(classify_failure(0, "conn reset"), FailKind::Transient);
        assert_eq!(classify_failure(400, "validation"), FailKind::Other);
        assert!(FailKind::Overloaded.is_capacity() && !FailKind::Transient.is_capacity());
    }

    #[tokio::test]
    async fn overload_hook_fires_and_final_error_is_typed() {
        let (url, _reqs) = mock(vec![
            (529, r#"{"message":"Overloaded"}"#.into()),
            (429, r#"{"message":"slow"}"#.into()),
            (529, r#"{"message":"Overloaded"}"#.into()),
        ])
        .await;
        let seen: Arc<std::sync::Mutex<Vec<OverloadEvent>>> = Arc::default();
        let s2 = seen.clone();
        let be = BedrockBackend::new("us-east-1", "m")
            .with_endpoint(&url)
            .with_auth(Auth::Bearer("T".into()))
            .with_retry(2, Duration::from_millis(1))
            .with_overload_hook(Arc::new(move |e| s2.lock().unwrap().push(e.clone())));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let err = be
            .run_turn(req(3), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        let be_err = err.downcast_ref::<BedrockError>().expect("typed error");
        assert_eq!(be_err.kind, FailKind::Overloaded);
        assert_eq!(be_err.status, 529);
        assert_eq!(be_err.retries, 2);
        assert!(err.to_string().contains("HTTP 529"));
        let ev = seen.lock().unwrap();
        assert_eq!(ev.len(), 3);
        assert_eq!(ev[0].kind, FailKind::Overloaded);
        assert_eq!(ev[1].kind, FailKind::Throttled);
        assert!(ev[0].retry_in.is_some() && ev[2].retry_in.is_none());
    }

    #[tokio::test]
    async fn alias_resolution_effort_and_cache_on_the_wire() {
        let (url, reqs) = mock(vec![(200, end_resp("ok"))]).await;
        let be = BedrockBackend::new("eu-west-1", "m")
            .with_streaming(false)
            .with_endpoint(&url)
            .with_auth(Auth::Bearer("T".into()))
            .with_effort(Some(Effort::Low))
            .with_prompt_cache(true);
        let mut rq = req(2);
        rq.model = Some("sonnet".into());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        be.run_turn(rq, Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        let rs = reqs.lock().unwrap();
        assert!(rs[0]
            .starts_with("POST /model/eu.anthropic.claude-sonnet-4-5-20250929-v1%3A0/converse"));
        assert!(rs[0].contains("budget_tokens"));
        assert!(rs[0].contains("cachePoint"));
    }

    // ---- ConverseStream ----

    use super::eventstream::{event, exception};

    /// Serves each reply in turn as a raw event-stream body: the chunks are written with a pause
    /// between them (so frames split across TCP reads), then the connection closes, unless
    /// `hang` keeps it open. Records request heads.
    async fn stream_mock(
        replies: Vec<(u16, Vec<Vec<u8>>, bool)>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let reqs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let r2 = reqs.clone();
        tokio::spawn(async move {
            for (status, chunks, hang) in replies {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    let n = s.read(&mut tmp).await.unwrap();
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
                let ct = if status == 200 {
                    "application/vnd.amazon.eventstream"
                } else {
                    "application/json"
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: {ct}\r\nconnection: close\r\n\r\n"
                );
                s.write_all(head.as_bytes()).await.unwrap();
                tokio::spawn(async move {
                    for c in chunks {
                        if s.write_all(&c).await.is_err() {
                            return;
                        }
                        let _ = s.flush().await;
                        tokio::time::sleep(Duration::from_millis(15)).await;
                    }
                    if hang {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                    let _ = s.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), reqs)
    }

    fn text_events(parts: &[&str], stop: &str) -> Vec<u8> {
        let mut v = event("messageStart", &json!({"role":"assistant"}));
        for p in parts {
            v.extend(event(
                "contentBlockDelta",
                &json!({"contentBlockIndex":0,"delta":{"text":p}}),
            ));
        }
        v.extend(event("contentBlockStop", &json!({"contentBlockIndex":0})));
        v.extend(event("messageStop", &json!({"stopReason":stop})));
        v.extend(event(
            "metadata",
            &json!({"usage":{"inputTokens":9,"outputTokens":3,"totalTokens":12,
                "cacheReadInputTokens":4,"cacheWriteInputTokens":2},"metrics":{"latencyMs":1}}),
        ));
        v
    }
    fn tool_events() -> Vec<u8> {
        let mut v = event("messageStart", &json!({"role":"assistant"}));
        v.extend(event(
            "contentBlockDelta",
            &json!({"contentBlockIndex":0,"delta":{"text":"calling"}}),
        ));
        v.extend(event("contentBlockStop", &json!({"contentBlockIndex":0})));
        v.extend(event(
            "contentBlockStart",
            &json!({"contentBlockIndex":1,"start":{"toolUse":{"toolUseId":"t1","name":"echo"}}}),
        ));
        for f in ["{\"x\"", ":1}"] {
            v.extend(event(
                "contentBlockDelta",
                &json!({"contentBlockIndex":1,"delta":{"toolUse":{"input":f}}}),
            ));
        }
        v.extend(event("contentBlockStop", &json!({"contentBlockIndex":1})));
        v.extend(event("messageStop", &json!({"stopReason":"tool_use"})));
        v
    }
    /// Split bytes into small uneven pieces, cutting through frame headers and payloads.
    fn shred(b: &[u8]) -> Vec<Vec<u8>> {
        b.chunks(7).map(|c| c.to_vec()).collect()
    }
    fn sbackend(url: &str) -> BedrockBackend {
        backend(url).with_streaming(true)
    }
    async fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Event>) -> Vec<Event> {
        let mut v = Vec::new();
        while let Ok(e) = rx.try_recv() {
            v.push(e);
        }
        v
    }

    #[tokio::test]
    async fn streams_text_and_tool_loop_with_split_chunks() {
        let (url, reqs) = stream_mock(vec![
            (200, shred(&tool_events()), false),
            (200, shred(&text_events(&["do", "ne"], "end_turn")), false),
        ])
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tools = Arc::new(Tools(AtomicUsize::new(0)));
        let res = sbackend(&url)
            .run_turn(req(5), tools.clone(), tx)
            .await
            .unwrap();
        assert_eq!(res.text, "done");
        assert_eq!(tools.0.load(Ordering::SeqCst), 1);
        assert_eq!(res.usage.cache_read_tokens, 4);
        assert_eq!(res.usage.cache_write_tokens, 2);
        let r = reqs.lock().unwrap().clone();
        assert!(r[0].starts_with("POST /model/us.anthropic.m-v1%3A0/converse-stream "));
        let texts: Vec<String> = drain(&mut rx)
            .await
            .into_iter()
            .filter_map(|e| match e {
                Event::Text(t) => Some(t),
                _ => None,
            })
            .collect();
        // Deltas arrive live and are not repeated after assembly.
        assert_eq!(texts, vec!["calling", "do", "ne"]);
        match &res.new_messages[0].content[1] {
            Block::ToolUse { input, .. } => assert_eq!(input["x"], 1),
            b => panic!("{b:?}"),
        }
    }

    #[tokio::test]
    async fn mid_stream_throttle_retries_and_exhausts_typed() {
        let mut broken = event("messageStart", &json!({"role":"assistant"}));
        broken.extend(event(
            "contentBlockDelta",
            &json!({"contentBlockIndex":0,"delta":{"text":"par"}}),
        ));
        broken.extend(exception("throttlingException", "Too many requests"));
        let (url, reqs) = stream_mock(vec![
            (200, shred(&broken), false),
            (200, shred(&text_events(&["ok"], "end_turn")), false),
        ])
        .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let res = sbackend(&url)
            .run_turn(req(5), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        assert_eq!(res.text, "ok");
        assert_eq!(reqs.lock().unwrap().len(), 2);
        let evs = drain(&mut rx).await;
        assert!(evs
            .iter()
            .any(|e| matches!(e, Event::Notice(n) if n.contains("partial output is discarded"))));
        // The live "par" delta is retracted before the retry re-sends the response.
        let order: Vec<&str> = evs
            .iter()
            .filter_map(|e| match e {
                Event::Text(t) => Some(t.as_str()),
                Event::Retract => Some("<retract>"),
                _ => None,
            })
            .collect();
        assert_eq!(order, vec!["par", "<retract>", "ok"]);

        let (url, _r) = stream_mock(vec![(200, vec![broken.clone()], false)]).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = sbackend(&url)
            .with_retry(0, Duration::from_millis(1))
            .run_turn(req(5), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert_eq!(classify(&e), ErrKind::Throttle);

        let mut bad = broken.clone();
        bad.extend(exception("modelStreamErrorException", "x"));
        let (url, _r) = stream_mock(vec![(
            200,
            vec![event("messageStart", &json!({"role":"assistant"})), {
                exception("modelStreamErrorException", "boom")
            }],
            false,
        )])
        .await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = sbackend(&url)
            .with_retry(0, Duration::from_millis(1))
            .run_turn(req(5), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert_eq!(classify(&e), ErrKind::Transient);
    }

    #[tokio::test]
    async fn bad_crc_and_truncated_streams_fail_then_retry() {
        let mut good = text_events(&["ok"], "end_turn");
        let mut corrupt = good.clone();
        let n = corrupt.len();
        corrupt[n / 2] ^= 0x55;
        let (url, reqs) = stream_mock(vec![
            (200, shred(&corrupt), false),
            // Cut off before messageStop.
            (200, vec![good[..good.len() / 3].to_vec()], false),
            (200, shred(&good), false),
        ])
        .await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let res = sbackend(&url)
            .run_turn(req(5), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        assert_eq!(res.text, "ok");
        assert_eq!(reqs.lock().unwrap().len(), 3);
        good.clear();
    }

    #[tokio::test]
    async fn falls_back_to_plain_converse_when_streaming_rejected() {
        let denied =
            r#"{"message":"not authorized to perform: bedrock:InvokeModelWithResponseStream"}"#;
        let (url, reqs) = mock(vec![
            (403, denied.into()),
            (200, end_resp("plain")),
            (200, end_resp("again")),
        ])
        .await;
        let be = sbackend(&url);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let res = be
            .run_turn(req(5), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        assert_eq!(res.text, "plain");
        let evs = drain(&mut rx).await;
        assert!(evs
            .iter()
            .any(|e| matches!(e, Event::Notice(n) if n.contains("rejected streaming"))));
        // Text still reaches the channel (non-streamed path), and the choice is remembered.
        assert!(evs
            .iter()
            .any(|e| matches!(e, Event::Text(t) if t == "plain")));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let res = be
            .run_turn(req(5), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        assert_eq!(res.text, "again");
        {
            let r = reqs.lock().unwrap();
            assert!(r[0].contains("/converse-stream "));
            assert!(r[1].starts_with("POST /model/us.anthropic.m-v1%3A0/converse "));
            assert!(r[2].contains("/converse "));
        }

        // A real auth failure is not mistaken for a streaming rejection.
        let (url, reqs) = mock(vec![(403, r#"{"message":"AccessDeniedException"}"#.into())]).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = sbackend(&url)
            .run_turn(req(5), Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap_err();
        assert_eq!(classify(&e), ErrKind::Auth);
        assert_eq!(reqs.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn idle_timeout_applies_between_chunks_and_falls_back() {
        let part = text_events(&["x"], "end_turn");
        let (url, _r) = stream_mock(vec![
            // First chunk arrives, then silence.
            (200, vec![part[..20].to_vec()], true),
            (200, shred(&text_events(&["fb"], "end_turn")), false),
        ])
        .await;
        let mut r = fb_req(&["fb"]);
        r.ctl.idle_timeout = Some(Duration::from_millis(200));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let res = sbackend(&url)
            .with_retry(0, Duration::from_millis(1))
            .run_turn(r, Arc::new(Tools(AtomicUsize::new(0))), tx)
            .await
            .unwrap();
        assert_eq!(res.text, "fb");
    }

    #[tokio::test]
    async fn cancel_mid_stream_keeps_history_valid() {
        let mut v = event("messageStart", &json!({"role":"assistant"}));
        v.extend(event(
            "contentBlockDelta",
            &json!({"contentBlockIndex":0,"delta":{"text":"partial"}}),
        ));
        let (url, _r) = stream_mock(vec![(200, vec![v], true)]).await;
        let tok = CancelToken::new();
        let mut r = req(5);
        r.ctl.cancel = tok.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let h = tokio::spawn(async move {
            sbackend(&url)
                .run_turn(r, Arc::new(Tools(AtomicUsize::new(0))), tx)
                .await
        });
        loop {
            if let Some(Event::Text(t)) = rx.recv().await {
                assert_eq!(t, "partial");
                break;
            }
        }
        tok.cancel();
        let e = h.await.unwrap().unwrap_err();
        assert_eq!(classify(&e), ErrKind::Cancelled);
        // The unfinished assistant message is never committed, so no dangling tool_use remains
        // (nothing to preserve: the plain error is returned).
        assert!(e.downcast_ref::<crate::backend::TurnFailed>().is_none());
    }
}
