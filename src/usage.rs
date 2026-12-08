//! Usage / cost accounting: pricing table, per-turn stats, context meter, backend capability
//! flags and the persisted per-session usage log (`<home>/usage/<session>.jsonl`).
//!
//! Spec: turn-stats-footer.md (footer), providers.md (capability flags, context meter),
//! agent-host-contract.md (usage/billing persisted per session).
use crate::types::{Message, Usage};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------------------------
// Pricing

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

const fn p(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Pricing {
    Pricing {
        input,
        output,
        cache_read,
        cache_write,
    }
}

/// Best-effort list-price lookup by model id substring (Bedrock ids like
/// `us.anthropic.claude-sonnet-4-5-20250929-v1:0`, API ids, and short aliases). `None` when unknown.
pub fn pricing_for(model: &str) -> Option<Pricing> {
    // The model registry is the source of truth (aliases, fable ids, 5.x models).
    if let Some(i) = crate::models::Registry::load().find(model) {
        let r = i.pricing;
        return Some(p(r.input, r.output, r.cache_read, r.cache_write));
    }
    let m = model.to_ascii_lowercase();
    if !(m.contains("claude") || m == "opus" || m == "sonnet" || m == "haiku") {
        return None;
    }
    if m.contains("opus") {
        // Opus 4.5 and later were repriced.
        let newer = [
            "opus-4-5", "opus-4-6", "opus-4-7", "opus-4-8", "opus-5", "opus-4.5",
        ]
        .iter()
        .any(|s| m.contains(s));
        return Some(if newer {
            p(5.0, 25.0, 0.5, 6.25)
        } else {
            p(15.0, 75.0, 1.5, 18.75)
        });
    }
    if m.contains("sonnet") {
        return Some(p(3.0, 15.0, 0.3, 3.75));
    }
    if m.contains("haiku") {
        if m.contains("3-5") || m.contains("3.5") {
            return Some(p(0.8, 4.0, 0.08, 1.0));
        }
        if m.contains("haiku-3") || m.contains("3-haiku") {
            return Some(p(0.25, 1.25, 0.03, 0.3));
        }
        return Some(p(1.0, 5.0, 0.1, 1.25));
    }
    None
}

/// Cost in USD of `u` on `model`; `None` when the model has no known price.
pub fn cost_usd(u: &Usage, model: &str) -> Option<f64> {
    let pr = pricing_for(model)?;
    let t = |n: u64, per_m: f64| n as f64 * per_m / 1_000_000.0;
    Some(
        t(u.input_tokens, pr.input)
            + t(u.output_tokens, pr.output)
            + t(u.cache_read_tokens, pr.cache_read)
            + t(u.cache_write_tokens, pr.cache_write),
    )
}

/// Cost of `u` on `model`: the backend-reported cost when present, else the price table.
pub fn price(u: &Usage, model: Option<&str>) -> Option<f64> {
    u.reported_cost_usd
        .or_else(|| model.and_then(|m| cost_usd(u, m)))
}

/// `[agent] max_cost_usd`: per-turn spend cap in USD; `None` when unset or 0.
pub fn max_cost_usd() -> Option<f64> {
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Agent {
        max_cost_usd: f64,
    }
    let a: Agent = crate::memcfg::section("agent");
    (a.max_cost_usd > 0.0).then_some(a.max_cost_usd)
}

// ---------------------------------------------------------------------------------------------
// Context meter

/// Context window in tokens for a model id (1M for `[1m]`/`-1m` variants, else 200k).
pub fn context_window(model: &str) -> u64 {
    if let Some(i) = crate::models::Registry::load().find(model) {
        return i.window;
    }
    let m = model.to_ascii_lowercase();
    if m.contains("[1m]") || m.contains("-1m") || m.contains(":1m") {
        1_000_000
    } else {
        200_000
    }
}

/// Rough token estimate for a request (chars / 4) since backends only report summed usage.
pub fn estimate_tokens(system: &str, messages: &[Message]) -> u64 {
    let mut chars = system.chars().count();
    for m in messages {
        for b in &m.content {
            chars += match b {
                crate::types::Block::Text { text } => text.chars().count(),
                crate::types::Block::ToolUse { name, input, .. } => {
                    name.len() + input.to_string().len()
                }
                crate::types::Block::ToolResult { content, .. } => content.chars().count(),
            };
        }
    }
    (chars as u64).div_ceil(4)
}

/// Percent (0-100+, one decimal) of the window used.
pub fn context_pct(used: u64, window: u64) -> f64 {
    if window == 0 {
        return 0.0;
    }
    ((used as f64 / window as f64) * 1000.0).round() / 10.0
}

/// `[agent] meter` (default on): append the one-line meter to each tool-result message.
pub fn meter_enabled() -> bool {
    #[derive(serde::Deserialize)]
    #[serde(default)]
    struct Agent {
        meter: bool,
    }
    impl Default for Agent {
        fn default() -> Self {
            Self { meter: true }
        }
    }
    crate::memcfg::section::<Agent>("agent").meter
}

/// Inputs of one meter line.
pub struct Meter {
    pub iter: u32,
    pub max_iter: u32,
    /// Prompt tokens in context: the last response's real count, or an estimate.
    pub context: u64,
    /// `context` is a chars/4 estimate (history was rewritten since the last response).
    pub estimated: bool,
    pub window: u64,
    /// Share of the last response's prompt that came from the cache (0-100).
    pub cached_pct: u64,
    /// Turn totals: all prompt tokens sent and output tokens received.
    pub input: u64,
    pub output: u64,
    /// Spend so far, `None` when the model is unpriced; `cap` is `max_cost_usd` when set.
    pub cost: Option<f64>,
    pub cap: Option<f64>,
    pub elapsed_secs: f64,
}

fn short_tokens(n: u64) -> String {
    fmt_tokens(n).replace(".0k", "k")
}

/// The model-visible meter: `[meter] iter 7/40 | context 48.2k/200k (24%, cached 82%) | in 310k
/// out 6.2k | $0.84/$2.00 | 3.2 min`.
pub fn meter_line(m: &Meter) -> String {
    let tilde = if m.estimated { "~" } else { "" };
    let pct = context_pct(m.context, m.window).round();
    let mut s = format!(
        "[meter] iter {}/{} | context {tilde}{}/{} ({tilde}{pct}%, cached {}%) | in {} out {}",
        m.iter,
        m.max_iter,
        short_tokens(m.context),
        short_tokens(m.window),
        m.cached_pct,
        short_tokens(m.input),
        short_tokens(m.output),
    );
    if let Some(c) = m.cost {
        s.push_str(&format!(" | {}", fmt_cost(c)));
        if let Some(cap) = m.cap {
            s.push_str(&format!("/{}", fmt_cost(cap)));
        }
    }
    s.push_str(&format!(" | {:.1} min", m.elapsed_secs / 60.0));
    s
}

// ---------------------------------------------------------------------------------------------
// Backend capability flags

/// What a backend can do; lets the engine and CLI degrade gracefully instead of name-matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    /// Emits `Event::Text` incrementally.
    pub streaming: bool,
    /// Tools run in-process through the Gate (vs. a delegated runtime).
    pub in_process_tools: bool,
    /// Supports prompt-cache accounting.
    pub prompt_caching: bool,
    /// Reports per-turn token usage.
    pub reports_usage: bool,
    /// Streams reasoning (`Event::Thinking`).
    pub thinking: bool,
    /// dev-team compacts history itself (false when the provider runtime owns context).
    pub engine_compaction: bool,
}

impl Capabilities {
    pub fn for_backend(name: &str) -> Self {
        match name {
            "bedrock" => Self {
                streaming: true,
                in_process_tools: true,
                prompt_caching: true,
                reports_usage: true,
                thinking: true,
                engine_compaction: true,
            },
            _ => Self {
                streaming: false,
                in_process_tools: true,
                prompt_caching: false,
                reports_usage: false,
                thinking: false,
                engine_compaction: true,
            },
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Turn stats + footer

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnStats {
    pub duration_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub model: Option<String>,
    /// Model that actually served the turn when it differs from `model` (fallback, alias).
    #[serde(default)]
    pub served_model: Option<String>,
    /// Estimated share of the context window used, percent.
    #[serde(default)]
    pub context_pct: Option<f64>,
    /// The prompt cache was rebuilt: bytes written, none read, on a long context.
    #[serde(default)]
    pub cache_rewrite: bool,
    /// Likely rebuild, estimated from an idle gap past the cache lifetime (no provider signal).
    #[serde(default)]
    pub cache_rewrite_likely: bool,
    /// Time to first token, when the backend streamed.
    #[serde(default)]
    pub ttft_ms: Option<u64>,
    /// Transient-error retries spent on the turn.
    #[serde(default)]
    pub retries: u32,
}

/// Context size (tokens) from which a cache rebuild is worth flagging.
pub const CACHE_REWRITE_MIN_TOKENS: u64 = 20_000;
/// Bedrock prompt-cache lifetime (seconds): an idle gap this long expires the cache.
pub const CACHE_TTL_SECS: i64 = 300;

static SHOW_FOOTER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
static CACHE_ESTIMATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Apply `show_turn_stats` / `turn_cache_estimate` from config.
pub fn set_footer_settings(show: bool, estimate: bool) {
    SHOW_FOOTER.store(show, std::sync::atomic::Ordering::Relaxed);
    CACHE_ESTIMATE.store(estimate, std::sync::atomic::Ordering::Relaxed);
}
pub fn footer_enabled() -> bool {
    SHOW_FOOTER.load(std::sync::atomic::Ordering::Relaxed)
}

/// Idle-gap estimate: the previous turn ended at least the cache lifetime ago on a long context.
pub fn cache_likely_expired(idle_secs: i64, context_tokens: u64) -> bool {
    idle_secs >= CACHE_TTL_SECS && context_tokens >= CACHE_REWRITE_MIN_TOKENS
}

impl TurnStats {
    pub fn new(usage: &Usage, duration_ms: u64, model: Option<&str>) -> Self {
        Self {
            duration_ms,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            cost_usd: price(usage, model),
            model: model.map(str::to_string),
            served_model: None,
            context_pct: None,
            cache_rewrite: usage.cache_write_tokens > 0
                && usage.cache_read_tokens == 0
                && usage.input_tokens + usage.cache_write_tokens >= CACHE_REWRITE_MIN_TOKENS,
            cache_rewrite_likely: false,
            ttft_ms: None,
            retries: 0,
        }
    }

    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_write_tokens
    }

    /// Muted one-line footer, e.g. `3.2s · 1.2k in / 340 out · cache 8k read · $0.0123 · ctx 4.1%`.
    pub fn footer(&self) -> String {
        let mut parts = vec![fmt_duration(self.duration_ms)];
        parts.push(format!(
            "{} in / {} out",
            fmt_tokens(self.input_tokens),
            fmt_tokens(self.output_tokens)
        ));
        if self.cache_read_tokens > 0 || self.cache_write_tokens > 0 {
            parts.push(format!(
                "cache {} read / {} write",
                fmt_tokens(self.cache_read_tokens),
                fmt_tokens(self.cache_write_tokens)
            ));
        }
        if let Some(c) = self.cost_usd {
            parts.push(fmt_cost(c));
        }
        if let Some(p) = self.context_pct {
            parts.push(format!("ctx {p:.1}%"));
        }
        parts.push(self.model.clone().unwrap_or_else(|| "auto".into()));
        if self.cache_rewrite {
            parts.push("cache rebuilt".into());
        } else if self.cache_rewrite_likely {
            parts.push("cache likely rebuilt".into());
        }
        if let Some(t) = self.ttft_ms {
            parts.push(format!("ttft {}", fmt_duration(t)));
        }
        if self.retries > 0 {
            parts.push(format!(
                "{} retr{}",
                self.retries,
                if self.retries == 1 { "y" } else { "ies" }
            ));
        }
        if let Some(m) = &self.served_model {
            if self.model.as_deref() != Some(m.as_str()) {
                parts.push(format!("served by {m}"));
            }
        }
        parts.join(" · ")
    }
}

pub fn fmt_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

pub fn fmt_tokens(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    }
}

pub fn fmt_cost(c: f64) -> String {
    if c < 0.01 {
        format!("${c:.4}")
    } else {
        format!("${c:.2}")
    }
}

// ---------------------------------------------------------------------------------------------
// Persistence

/// One persisted turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub ts: DateTime<Utc>,
    pub session_id: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub backend: String,
    #[serde(flatten)]
    pub stats: TurnStats,
}

/// Append-only per-session usage logs under one directory.
#[derive(Debug, Clone)]
pub struct UsageStore {
    root: PathBuf,
}

impl UsageStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn default_location() -> Self {
        Self::new(crate::paths::home().join("usage"))
    }
    /// Usage dir that sits next to a sessions dir (`<home>/sessions` -> `<home>/usage`).
    pub fn beside_sessions(sessions_root: &Path) -> Self {
        Self::new(sessions_root.with_file_name("usage"))
    }
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, session_id: &str) -> Result<PathBuf> {
        if session_id.is_empty()
            || !session_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            anyhow::bail!("invalid session id: {session_id:?}");
        }
        Ok(self.root.join(format!("{session_id}.jsonl")))
    }

    pub fn record(&self, r: &UsageRecord) -> Result<()> {
        crate::store::append_line(&self.path(&r.session_id)?, &serde_json::to_string(r)?)
    }

    pub fn load_session(&self, session_id: &str) -> Result<Vec<UsageRecord>> {
        let p = self.path(session_id)?;
        Ok(parse_lines(&std::fs::read_to_string(p).unwrap_or_default()))
    }

    /// Every record across all sessions, oldest first.
    pub fn load_all(&self) -> Result<Vec<UsageRecord>> {
        let mut out = vec![];
        let Ok(rd) = std::fs::read_dir(&self.root) else {
            return Ok(out);
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "jsonl") {
                out.extend(parse_lines(
                    &std::fs::read_to_string(&p).unwrap_or_default(),
                ));
            }
        }
        out.sort_by_key(|r| r.ts);
        Ok(out)
    }
}

fn parse_lines(s: &str) -> Vec<UsageRecord> {
    s.lines()
        .filter_map(|l| serde_json::from_str(l.trim()).ok())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Per-turn accounting helper used by the engine

/// Captures turn start (elapsed time) and the request-side context estimate.
pub struct TurnAcct {
    started: std::time::Instant,
    model: Option<String>,
    est_tokens: u64,
}

impl TurnAcct {
    pub fn start(system: &str, history: &[Message], model: Option<&str>) -> Self {
        Self {
            started: std::time::Instant::now(),
            model: model.map(str::to_string),
            est_tokens: estimate_tokens(system, history),
        }
    }

    /// Build stats, emit `Event::Context` + `Event::Stats`, and persist a record (errors are
    /// reported as a notice, never fail the turn).
    pub fn finish(
        &self,
        usage: &Usage,
        store: &UsageStore,
        session_id: &str,
        agent: &str,
        backend: &str,
        events: &crate::types::EventTx,
    ) -> TurnStats {
        use crate::types::Event;
        let ms = self.started.elapsed().as_millis() as u64;
        let mut stats = TurnStats::new(usage, ms, self.model.as_deref());
        // Report the resolved profile id, not the alias the user typed.
        if let Some(m) = self.model.as_deref() {
            let region = std::env::var("AWS_REGION")
                .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
                .unwrap_or_else(|_| "us-east-1".into());
            let r = crate::models::Registry::load().resolve(m, &region);
            if r.expanded {
                stats.model = Some(r.id);
            }
        }
        let window = context_window(self.model.as_deref().unwrap_or(""));
        // Prefer the real prompt size the backend reported over the chars/4 estimate.
        let actual = usage.prompt_tokens();
        let used = if actual > 0 { actual } else { self.est_tokens };
        let pct = context_pct(used, window);
        stats.context_pct = Some(pct);
        if CACHE_ESTIMATE.load(std::sync::atomic::Ordering::Relaxed) && !stats.cache_rewrite {
            let prev = store
                .load_session(session_id)
                .ok()
                .and_then(|r| r.last().map(|l| l.ts));
            if let Some(prev) = prev {
                stats.cache_rewrite_likely =
                    cache_likely_expired((Utc::now() - prev).num_seconds(), self.est_tokens);
            }
        }
        let _ = events.send(Event::Context { used, window, pct });
        let _ = events.send(Event::Stats(stats.clone()));
        let rec = UsageRecord {
            ts: Utc::now(),
            session_id: session_id.to_string(),
            agent: agent.to_string(),
            backend: backend.to_string(),
            stats: stats.clone(),
        };
        if let Err(e) = store.record(&rec) {
            let _ = events.send(Event::Notice(format!("could not record usage: {e:#}")));
        }
        stats
    }
}

// ---------------------------------------------------------------------------------------------
// Aggregation (`dev-team usage`)

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Totals {
    pub turns: u64,
    pub duration_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
    /// Turns whose model had no known price (cost excluded).
    pub unpriced_turns: u64,
}

impl Totals {
    pub fn add(&mut self, r: &UsageRecord) {
        let s = &r.stats;
        self.turns += 1;
        self.duration_ms += s.duration_ms;
        self.input_tokens += s.input_tokens;
        self.output_tokens += s.output_tokens;
        self.cache_read_tokens += s.cache_read_tokens;
        self.cache_write_tokens += s.cache_write_tokens;
        match s.cost_usd {
            Some(c) => self.cost_usd += c,
            None => self.unpriced_turns += 1,
        }
    }
    /// Share of prompt tokens served from the cache, 0..=1 (0 when there were none).
    pub fn cached_share(&self) -> f64 {
        let prompt = self.input_tokens + self.cache_read_tokens + self.cache_write_tokens;
        if prompt == 0 {
            0.0
        } else {
            self.cache_read_tokens as f64 / prompt as f64
        }
    }
    pub fn line(&self) -> String {
        let mut s = format!(
            "{} turns · {} in / {} out",
            self.turns,
            fmt_tokens(self.input_tokens),
            fmt_tokens(self.output_tokens)
        );
        if self.cache_read_tokens > 0 || self.cache_write_tokens > 0 {
            s += &format!(
                " · cache {} r / {} w ({:.0}% of input)",
                fmt_tokens(self.cache_read_tokens),
                fmt_tokens(self.cache_write_tokens),
                self.cached_share() * 100.0
            );
        }
        s += &format!(" · {}", fmt_cost(self.cost_usd));
        if self.unpriced_turns > 0 {
            s += &format!(" (+{} unpriced)", self.unpriced_turns);
        }
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    Session,
    Day,
    Model,
    Agent,
    /// Where the session came from (slack, telegram, webhook, cron, ... or `cli`).
    Channel,
}

/// Channel of a session, read from a title prefix such as `slack: ...` (default `cli`).
pub fn channel_from_title(title: &str) -> String {
    const KNOWN: &[&str] = &[
        "slack",
        "telegram",
        "webhook",
        "http",
        "cron",
        "heartbeat",
        "taskq",
        "monitor",
    ];
    let head = title
        .split(|c: char| c == ':' || c == '/' || c.is_whitespace())
        .next()
        .unwrap_or("")
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if KNOWN.contains(&head.as_str()) {
        head
    } else {
        "cli".into()
    }
}

/// Records on/after `since` grouped by key; sorted by key.
pub fn aggregate(
    records: &[UsageRecord],
    by: GroupBy,
    since: Option<DateTime<Utc>>,
) -> (Totals, BTreeMap<String, Totals>) {
    aggregate_with(records, by, since, &|_| "cli".to_string())
}

/// Like [`aggregate`], with a session-id -> channel lookup for `GroupBy::Channel`.
pub fn aggregate_with(
    records: &[UsageRecord],
    by: GroupBy,
    since: Option<DateTime<Utc>>,
    channel: &dyn Fn(&str) -> String,
) -> (Totals, BTreeMap<String, Totals>) {
    let mut total = Totals::default();
    let mut groups: BTreeMap<String, Totals> = BTreeMap::new();
    for r in records.iter().filter(|r| since.is_none_or(|s| r.ts >= s)) {
        let key = match by {
            GroupBy::Session => r.session_id.clone(),
            GroupBy::Day => r.ts.format("%Y-%m-%d").to_string(),
            GroupBy::Model => r.stats.model.clone().unwrap_or_else(|| "(unknown)".into()),
            GroupBy::Agent => r.agent.clone(),
            GroupBy::Channel => channel(&r.session_id),
        };
        total.add(r);
        groups.entry(key).or_default().add(r);
    }
    (total, groups)
}

/// Render the `dev-team usage` report. `session` limits to one session id (already resolved).
pub fn usage_report(
    store: &UsageStore,
    session: Option<&str>,
    by: GroupBy,
    days: Option<u32>,
    json: bool,
) -> Result<String> {
    let records = match session {
        Some(id) => store.load_session(id)?,
        None => store.load_all()?,
    };
    let since = days.map(|d| crate::store::days_before(Utc::now(), d as i64));
    usage_report_from(&records, since, by, json)
}

/// Render the report from loaded records and an explicit lower bound.
pub fn usage_report_from(
    records: &[UsageRecord],
    since: Option<DateTime<Utc>>,
    by: GroupBy,
    json: bool,
) -> Result<String> {
    let sessions = crate::store::sessions::SessionStore::default_location();
    let mut cache: std::collections::HashMap<String, String> = Default::default();
    let mut chan_of = |sid: &str| -> String {
        cache
            .entry(sid.to_string())
            .or_insert_with(|| {
                sessions
                    .meta(sid)
                    .map(|m| channel_from_title(&m.title))
                    .unwrap_or_else(|_| "cli".into())
            })
            .clone()
    };
    let resolved: std::collections::HashMap<String, String> = if by == GroupBy::Channel {
        records
            .iter()
            .map(|r| (r.session_id.clone(), chan_of(&r.session_id)))
            .collect()
    } else {
        Default::default()
    };
    let (total, groups) = aggregate_with(records, by, since, &|sid| {
        resolved.get(sid).cloned().unwrap_or_else(|| "cli".into())
    });
    if json {
        return Ok(serde_json::to_string_pretty(
            &serde_json::json!({"total": total, "groups": groups}),
        )?);
    }
    if total.turns == 0 {
        return Ok("no usage recorded".to_string());
    }
    let mut out = String::new();
    for (k, t) in &groups {
        out += &format!("{k}  {}\n", t.line());
    }
    out += &format!("total  {}\n", total.line());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Message;

    fn meter(estimated: bool, cost: Option<f64>, cap: Option<f64>) -> Meter {
        Meter {
            iter: 7,
            max_iter: 40,
            context: 48_200,
            estimated,
            window: 200_000,
            cached_pct: 82,
            input: 310_000,
            output: 6_200,
            cost,
            cap,
            elapsed_secs: 192.0,
        }
    }

    #[test]
    fn meter_line_with_price_and_cap() {
        assert_eq!(
            meter_line(&meter(false, Some(0.84), Some(2.0))),
            "[meter] iter 7/40 | context 48.2k/200k (24%, cached 82%) | in 310k out 6.2k | $0.84/$2.00 | 3.2 min"
        );
    }

    #[test]
    fn meter_line_hides_cost_when_unpriced_and_cap_when_unset() {
        let l = meter_line(&meter(false, None, Some(2.0)));
        assert!(!l.contains('$') && l.ends_with("| 3.2 min"), "{l}");
        let l = meter_line(&meter(false, Some(0.84), None));
        assert!(l.contains("| $0.84 |"), "{l}");
    }

    #[test]
    fn meter_line_marks_an_estimate_with_a_tilde() {
        let l = meter_line(&meter(true, None, None));
        assert!(l.contains("context ~48.2k/200k (~24%, cached 82%)"), "{l}");
    }

    fn usage(i: u64, o: u64, cr: u64, cw: u64) -> Usage {
        Usage {
            input_tokens: i,
            output_tokens: o,
            cache_read_tokens: cr,
            cache_write_tokens: cw,
            reported_cost_usd: None,
            last_prompt_tokens: 0,
        }
    }

    #[test]
    fn price_matches_turn_stats_and_prefers_reported_cost() {
        let u = usage(1_000_000, 1_000_000, 1_000_000, 1_000_000);
        // Sonnet: 3 in + 15 out + 0.3 cache read + 3.75 cache write per million.
        let p = price(&u, Some("claude-sonnet-4")).unwrap();
        assert!((p - 22.05).abs() < 1e-9, "{p}");
        assert_eq!(
            TurnStats::new(&u, 0, Some("claude-sonnet-4")).cost_usd,
            Some(p)
        );
        assert!(price(&u, Some("amazon.nova-pro")).is_none());
        assert!(price(&u, None).is_none());
        let mut r = u.clone();
        r.reported_cost_usd = Some(1.5);
        assert_eq!(price(&r, None), Some(1.5));
    }

    #[test]
    fn totals_report_cached_share_of_input() {
        let rec = UsageRecord {
            ts: Utc::now(),
            session_id: "s".into(),
            agent: String::new(),
            backend: String::new(),
            stats: TurnStats::new(&usage(100, 10, 800, 100), 5, None),
        };
        let mut t = Totals::default();
        t.add(&rec);
        assert_eq!(t.cached_share(), 0.8);
        assert!(t.line().contains("(80% of input)"), "{}", t.line());
        // The persisted record keeps both cache counts.
        let back: UsageRecord =
            serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
        assert_eq!(
            (back.stats.cache_read_tokens, back.stats.cache_write_tokens),
            (800, 100)
        );
    }

    #[test]
    fn pricing_lookup() {
        let s = pricing_for("us.anthropic.claude-sonnet-4-5-20250929-v1:0").unwrap();
        assert_eq!((s.input, s.output), (3.0, 15.0));
        assert_eq!(pricing_for("claude-opus-4-1").unwrap().input, 15.0);
        assert_eq!(pricing_for("claude-opus-4-5").unwrap().input, 5.0);
        assert_eq!(pricing_for("claude-haiku-4-5").unwrap().input, 1.0);
        assert_eq!(pricing_for("claude-3-5-haiku-20241022").unwrap().input, 0.8);
        assert_eq!(pricing_for("sonnet").unwrap().output, 15.0);
        assert!(pricing_for("amazon.nova-pro").is_none());
    }

    #[test]
    fn registry_models_and_aliases_are_priced_with_registry_windows() {
        // fable ids and short aliases have no "claude" substring but are in the registry.
        assert_eq!(
            pricing_for("us.anthropic.claude-fable-5-1").unwrap().input,
            10.0
        );
        assert_eq!(pricing_for("fable-5.1").unwrap().output, 50.0);
        assert_eq!(pricing_for("sonnet-5.5-1m").unwrap().input, 3.0);
        assert_eq!(pricing_for("haiku-5.5").unwrap().input, 1.0);
        assert!(cost_usd(&usage(1000, 1000, 0, 0), "fable-5.1").is_some());
        // Same window whichever spelling is used.
        for m in [
            "haiku-5.5",
            "us.anthropic.claude-haiku-5-5",
            "global.anthropic.claude-haiku-5-5",
        ] {
            assert_eq!(context_window(m), 1_000_000, "{m}");
        }
    }

    #[test]
    fn turn_acct_uses_actual_prompt_tokens_for_context_pct() {
        let d = tempfile::tempdir().unwrap();
        let store = UsageStore::new(d.path());
        let hist = vec![Message::user_text("hi")];
        let a = TurnAcct::start("sys", &hist, Some("us.anthropic.claude-haiku-5-5"));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        // 4 in + 23_600 read + 3_000 written = 26_604 prompt tokens of a 1M window.
        let s = a.finish(
            &usage(4, 10, 23_600, 3_000),
            &store,
            "s1",
            "a",
            "bedrock",
            &tx,
        );
        assert_eq!(s.context_pct, Some(2.7));
        // A multi-request turn sums usage but the meter shows the latest request only.
        let mut u = usage(10_000, 5, 0, 0);
        u.add(&usage(20_000, 5, 0, 0));
        let s = a.finish(&u, &store, "s1", "a", "bedrock", &tx);
        assert_eq!(s.context_pct, Some(2.0));
    }

    #[test]
    fn cost_math_includes_cache() {
        let c = cost_usd(
            &usage(1_000_000, 100_000, 2_000_000, 1_000_000),
            "claude-sonnet-4",
        )
        .unwrap();
        // 3 + 1.5 + 0.6 + 3.75
        assert!((c - 8.85).abs() < 1e-9, "{c}");
        assert!(cost_usd(&usage(1, 1, 0, 0), "mystery").is_none());
    }

    #[test]
    fn context_meter() {
        assert_eq!(context_window("claude-sonnet-4-5"), 200_000);
        assert_eq!(context_window("claude-sonnet-4-5[1m]"), 1_000_000);
        assert_eq!(context_pct(50_000, 200_000), 25.0);
        assert_eq!(context_pct(1, 0), 0.0);
        let msgs = vec![Message::user_text("a".repeat(400))];
        assert_eq!(estimate_tokens(&"s".repeat(40), &msgs), 110);
    }

    #[test]
    fn capabilities_flags() {
        let b = Capabilities::for_backend("bedrock");
        assert!(b.in_process_tools && b.streaming && b.engine_compaction);
        assert!(!Capabilities::for_backend("zzz").reports_usage);
    }

    #[test]
    fn footer_rendering() {
        let mut s = TurnStats::new(&usage(1200, 340, 8000, 0), 3200, Some("claude-sonnet-4-5"));
        s.context_pct = Some(4.1);
        let f = s.footer();
        assert!(f.starts_with("3.2s · 1.2k in / 340 out"), "{f}");
        assert!(f.contains("cache 8.0k read / 0 write"), "{f}");
        assert!(f.contains("$0.0"), "{f}");
        assert!(f.contains("ctx 4.1% · claude-sonnet-4-5"), "{f}");
        let bare = TurnStats::new(&usage(5, 6, 0, 0), 12, Some("unknown-model"));
        assert_eq!(bare.footer(), "12ms · 5 in / 6 out · unknown-model");
        let mut sv = bare.clone();
        sv.served_model = Some("other".into());
        assert!(sv.footer().ends_with("served by other"));
        assert!(TurnStats::new(&usage(5, 6, 0, 0), 1, None)
            .footer()
            .ends_with("· auto"));
    }

    #[test]
    fn cache_rebuild_marker_and_idle_estimate() {
        let big = TurnStats::new(&usage(25_000, 100, 0, 24_000), 900, Some("m"));
        assert!(big.cache_rewrite && big.footer().contains("cache rebuilt"));
        assert!(!TurnStats::new(&usage(25_000, 100, 5_000, 24_000), 9, Some("m")).cache_rewrite);
        assert!(
            !TurnStats::new(&usage(500, 10, 0, 400), 9, Some("m")).cache_rewrite,
            "short contexts do not count"
        );
        assert!(cache_likely_expired(301, 20_000));
        assert!(!cache_likely_expired(299, 50_000));
        assert!(!cache_likely_expired(900, 19_999));
        let mut s = TurnStats::new(&usage(1, 1, 0, 0), 1, Some("m"));
        s.cache_rewrite_likely = true;
        s.ttft_ms = Some(420);
        s.retries = 2;
        let f = s.footer();
        assert!(
            f.contains("cache likely rebuilt")
                && f.contains("ttft 420ms")
                && f.contains("2 retries"),
            "{f}"
        );
    }

    #[test]
    fn turn_acct_emits_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let st = UsageStore::new(dir.path().join("usage"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let hist = vec![Message::user_text("hello")];
        let a = TurnAcct::start("sys", &hist, Some("claude-sonnet-4"));
        let s = a.finish(
            &usage(100, 50, 0, 0),
            &st,
            "sess1",
            "dev-team",
            "bedrock",
            &tx,
        );
        assert!(s.cost_usd.unwrap() > 0.0);
        assert!(s.context_pct.is_some());
        let mut kinds = vec![];
        while let Ok(e) = rx.try_recv() {
            kinds.push(matches!(e, crate::types::Event::Stats(_)));
        }
        assert_eq!(kinds.len(), 2);
        let recs = st.load_session("sess1").unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].backend, "bedrock");
        assert_eq!(recs[0].stats.output_tokens, 50);
    }

    #[test]
    fn report_text_and_json() {
        let dir = tempfile::tempdir().unwrap();
        let st = UsageStore::new(dir.path().join("usage"));
        assert_eq!(
            usage_report(&st, None, GroupBy::Day, None, false).unwrap(),
            "no usage recorded"
        );
        st.record(&UsageRecord {
            ts: Utc::now(),
            session_id: "a".into(),
            agent: "x".into(),
            backend: "b".into(),
            stats: TurnStats::new(&usage(10, 5, 0, 0), 100, Some("claude-sonnet-4")),
        })
        .unwrap();
        let t = usage_report(&st, None, GroupBy::Model, Some(7), false).unwrap();
        assert!(t.contains("claude-sonnet-4") && t.contains("total"), "{t}");
        let j = usage_report(&st, Some("a"), GroupBy::Session, None, true).unwrap();
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v["total"]["turns"], 1);
    }

    #[test]
    fn fmt_helpers() {
        assert_eq!(fmt_duration(90_000), "1m30s");
        assert_eq!(fmt_tokens(2_500_000), "2.50M");
        assert_eq!(fmt_cost(1.234), "$1.23");
    }

    #[test]
    fn store_roundtrip_and_aggregate() {
        let dir = tempfile::tempdir().unwrap();
        let st = UsageStore::new(dir.path().join("usage"));
        let mk = |sid: &str, model: &str, i: u64, ts: DateTime<Utc>| UsageRecord {
            ts,
            session_id: sid.into(),
            agent: "dev-team".into(),
            backend: "bedrock".into(),
            stats: TurnStats::new(&usage(i, 10, 0, 0), 1000, Some(model)),
        };
        let now = Utc::now();
        let old = now - chrono::Duration::days(10);
        st.record(&mk("s1", "claude-sonnet-4", 1000, now)).unwrap();
        st.record(&mk("s1", "claude-sonnet-4", 2000, now)).unwrap();
        st.record(&mk("s2", "mystery", 500, old)).unwrap();
        assert_eq!(st.load_session("s1").unwrap().len(), 2);
        assert!(st.load_session("nope").unwrap().is_empty());
        assert!(st.load_session("../x").is_err());
        let all = st.load_all().unwrap();
        assert_eq!(all.len(), 3);
        let (tot, g) = aggregate(&all, GroupBy::Session, None);
        assert_eq!(tot.turns, 3);
        assert_eq!(tot.unpriced_turns, 1);
        assert_eq!(g["s1"].input_tokens, 3000);
        let (tot, g) = aggregate(&all, GroupBy::Model, Some(now - chrono::Duration::days(1)));
        assert_eq!(tot.turns, 2);
        assert!(g.contains_key("claude-sonnet-4") && !g.contains_key("mystery"));
        assert!(tot.line().starts_with("2 turns"));
    }

    #[test]
    fn old_records_without_cache_fields_parse() {
        let l = r#"{"ts":"2026-01-01T00:00:00Z","session_id":"a","duration_ms":5,"input_tokens":1,"output_tokens":2}"#;
        let r = parse_lines(l);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].stats.cache_read_tokens, 0);
    }
}
