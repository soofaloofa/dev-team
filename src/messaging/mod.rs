//! Messaging: a channel-neutral transport abstraction plus webhook, Slack and Telegram adapters.
//!
//! Three layers, mirroring KiroCrew's `messaging` package:
//!   1. [`Transport`]: how one chat service sends text, edits it and renders approval prompts;
//!   2. [`driver::Driver`]: the channel-neutral turn loop (admission, dedupe, commands, history
//!      injection, the turn itself, chunked delivery, the approval ladder);
//!   3. session-key namespacing ([`session_id_for`]): `transport + channel + thread + generation`.
//!
//! Inbound HTTP (webhook, Slack Events API) rides [`http`]; Telegram long-polls `getUpdates`.
//! Configuration lives in `~/.dev-team/messaging.toml`; secrets are read from the environment
//! variables the file names, never from the file.
pub mod cmd;
pub mod driver;
pub mod history;
pub mod http;
pub mod render;
pub mod send_tool;
pub mod slack;
pub mod spool;
pub mod telegram;
pub mod webhook;

pub use cmd::{run_cmd, MessagingCmd};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Where a reply goes: one conversation (and optionally one thread) on one transport.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChatRef {
    pub transport: String,
    pub channel: String,
    pub thread: Option<String>,
}

impl ChatRef {
    pub fn new(transport: &str, channel: &str, thread: Option<&str>) -> Self {
        Self {
            transport: transport.into(),
            channel: channel.into(),
            thread: thread.map(String::from),
        }
    }
    /// Stable key used for the in-flight, generation and thread-follow tables.
    pub fn key(&self) -> String {
        match &self.thread {
            Some(t) => format!("{}:{}:{}", self.transport, self.channel, t),
            None => format!("{}:{}", self.transport, self.channel),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct InboundMessage {
    pub chat: ChatRef,
    /// Sender id on the transport (Slack user id, Telegram user id, webhook token id).
    pub sender: String,
    pub sender_name: Option<String>,
    pub text: String,
    /// The transport's id for this message (Slack `ts`, Telegram `message_id`); dedupe key.
    pub msg_id: String,
    /// Slack `ts` / Telegram message id this message would anchor a thread on.
    pub msg_ts: Option<String>,
    pub is_direct: bool,
    /// The bot was addressed (mention, or reply to the bot).
    pub mentioned: bool,
    /// Already authenticated by the transport (a verified webhook token): skips the allowlist.
    pub trusted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Approve,
    Deny,
    /// Approve and auto-approve further calls in this chat for a bounded time.
    Trust,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalAction {
    pub chat: ChatRef,
    pub sender: String,
    pub request_id: String,
    pub nonce: String,
    pub decision: Decision,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Inbound {
    Message(InboundMessage),
    Action(ApprovalAction),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalPrompt {
    pub request_id: String,
    pub nonce: String,
    pub tool: String,
    /// Redacted, bounded one-line description of the call.
    pub summary: String,
    pub reason: String,
}

impl ApprovalPrompt {
    /// Plain-text rendering for transports without buttons.
    pub fn text(&self) -> String {
        format!(
            "Approval needed [#{id}]: {tool} {summary}\n{reason}\nReply `approve {id}`, `deny {id}` or `trust {id}`.",
            id = self.request_id,
            tool = self.tool,
            summary = self.summary,
            reason = self.reason
        )
    }
}

/// One button of a picker: the label shown and the chat command pressing it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub label: String,
    pub command: String,
}

#[async_trait]
pub trait Transport: Send + Sync {
    fn name(&self) -> &str;
    /// Largest message body in characters (the driver chunks to this).
    fn max_chars(&self) -> usize {
        4000
    }
    /// Send one message; returns the transport's message id when it has one.
    async fn send(&self, to: &ChatRef, text: &str) -> Result<Option<String>>;
    /// Replace a message previously returned by `send`.
    async fn edit(&self, _to: &ChatRef, _msg_id: &str, _text: &str) -> Result<()> {
        Err(anyhow!("{} cannot edit messages", self.name()))
    }
    /// Approval prompt. The default is a plain message the user answers by typing.
    async fn send_approval(&self, to: &ChatRef, p: &ApprovalPrompt) -> Result<Option<String>> {
        self.send(to, &p.text()).await
    }
    /// A picker: `text` plus buttons that each run a chat command. Transports without buttons get
    /// the choices as a typed list.
    async fn send_choices(
        &self,
        to: &ChatRef,
        text: &str,
        choices: &[Choice],
    ) -> Result<Option<String>> {
        let mut body = text.to_string();
        for c in choices {
            body.push_str(&format!("\n- {}: `{}`", c.label, c.command));
        }
        self.send(to, &body).await
    }
    /// How GFM tables in a reply are shown on this target (see [`render::TableMode`]).
    fn table_mode(&self) -> render::TableMode {
        render::TableMode::Auto
    }
}

/// Split `text` into chunks of at most `max` characters, preferring paragraph, line then word
/// boundaries. Fenced code blocks that straddle a boundary are closed and reopened so each chunk
/// renders on its own.
pub fn chunk_text(text: &str, max: usize) -> Vec<String> {
    let max = max.max(16);
    if text.chars().count() <= max {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut rest: &str = text;
    let mut reopen: Option<String> = None;
    while !rest.is_empty() {
        let prefix = reopen.take().map(|l| format!("{l}\n")).unwrap_or_default();
        // Leave room for a closing fence.
        let budget = max.saturating_sub(prefix.chars().count() + 4).max(8);
        if rest.chars().count() <= budget {
            out.push(format!("{prefix}{rest}"));
            break;
        }
        let cut_byte = rest
            .char_indices()
            .nth(budget)
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        let window = &rest[..cut_byte];
        let split = window
            .rfind("\n\n")
            .map(|i| i + 2)
            .or_else(|| window.rfind('\n').map(|i| i + 1))
            .or_else(|| window.rfind(' ').map(|i| i + 1))
            .filter(|&i| i > 0)
            .unwrap_or(cut_byte);
        let (head, tail) = rest.split_at(split);
        let mut chunk = format!("{prefix}{}", head.trim_end_matches('\n'));
        // Is a fence left open inside this chunk?
        let mut open: Option<String> = None;
        for line in chunk.lines() {
            let t = line.trim_start();
            if t.starts_with("```") {
                open = match open {
                    Some(_) => None,
                    None => Some(t.trim_end().to_string()),
                };
            }
        }
        if let Some(opener) = open {
            chunk.push_str("\n```");
            reopen = Some(opener);
        }
        out.push(chunk);
        rest = tail.trim_start_matches('\n');
    }
    out
}

/// Session id for a conversation. Namespaced by transport, channel, thread and generation
/// (`/new` bumps the generation). Safe as a file name; long keys are hashed.
pub fn session_id_for(chat: &ChatRef, generation: u64) -> String {
    let raw = format!("{}-{}", chat.key().replace(':', "-"), generation);
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.len() <= 80 {
        return clean;
    }
    let h = hex::encode(Sha256::digest(raw.as_bytes()));
    format!("{}-{}", &clean[..40], &h[..16])
}

/// Constant-time string compare.
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut d = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        d |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    d == 0
}

// ---------------------------------------------------------------------------------------------
// configuration (~/.dev-team/messaging.toml)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    /// Approve every request (trusted operator, sandboxed host).
    Auto,
    /// Approve read-only tools, deny the rest.
    TrustReads,
    /// Ask the owner in chat; deny on silence.
    #[default]
    Interactive,
    /// Deny every request.
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Activation {
    /// Group messages are answered only when the bot is mentioned or the thread is followed.
    #[default]
    Mention,
    /// Answer every admitted message.
    Always,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ChannelPolicyCfg {
    pub enabled: bool,
    /// Sender ids allowed to talk to the agent. Empty = nobody (fail closed).
    pub allow: Vec<String>,
    /// Sender who may answer approvals; defaults to the first `allow` entry.
    pub owner: Option<String>,
    pub activation: Activation,
    pub agent: Option<String>,
    /// Channels whose history is persisted with the deeper observe window.
    pub observe: Vec<String>,
}

impl ChannelPolicyCfg {
    pub fn is_allowed(&self, sender: &str) -> bool {
        self.allow.iter().any(|a| a == sender)
    }
    pub fn owner_id(&self) -> Option<&str> {
        self.owner
            .as_deref()
            .or_else(|| self.allow.first().map(|s| s.as_str()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SlackCfg {
    #[serde(flatten)]
    pub policy: ChannelPolicyCfg,
    pub bot_token_env: String,
    pub signing_secret_env: String,
    pub api_base: String,
    /// The bot's own user id (resolved with `auth.test` at startup when empty).
    pub bot_user_id: String,
    /// How many sessions `sessions` / `/sessions` offer to resume.
    pub sessions_limit: usize,
}
impl Default for SlackCfg {
    fn default() -> Self {
        Self {
            policy: ChannelPolicyCfg::default(),
            bot_token_env: "SLACK_BOT_TOKEN".into(),
            signing_secret_env: "SLACK_SIGNING_SECRET".into(),
            api_base: "https://slack.com/api".into(),
            bot_user_id: String::new(),
            sessions_limit: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TelegramCfg {
    #[serde(flatten)]
    pub policy: ChannelPolicyCfg,
    pub bot_token_env: String,
    pub api_base: String,
    /// Without the leading `@`; resolved with `getMe` at startup when empty.
    pub bot_username: String,
    pub poll_timeout_secs: u64,
    /// Numeric Telegram user id of the owner: answers approvals and runs owner commands. Also
    /// allowed to talk to the bot. Overrides the first `allow` entry as the owner.
    pub owner_user_id: String,
    /// How many sessions `/sessions` offers to resume.
    pub sessions_limit: usize,
}
impl Default for TelegramCfg {
    fn default() -> Self {
        Self {
            policy: ChannelPolicyCfg::default(),
            bot_token_env: "TELEGRAM_BOT_TOKEN".into(),
            api_base: "https://api.telegram.org".into(),
            bot_username: String::new(),
            poll_timeout_secs: 30,
            owner_user_id: String::new(),
            sessions_limit: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebhookCfg {
    pub enabled: bool,
    /// Path of the agent hook; the status route is `<path>/status`.
    pub path: String,
    pub max_body_bytes: usize,
    pub max_concurrency: usize,
    /// Hosts a `callbackUrl` may point at (exact match). Empty = callbacks disabled.
    pub callback_hosts: Vec<String>,
    /// Upper bound for `wait: true` requests.
    pub wait_timeout_secs: u64,
}
impl Default for WebhookCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            path: "/hooks/agent".into(),
            max_body_bytes: http::DEFAULT_MAX_BODY,
            max_concurrency: 6,
            callback_hosts: vec![],
            wait_timeout_secs: 120,
        }
    }
}

/// What a message that arrives while a turn is running does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(from = "String", rename_all = "lowercase")]
pub enum QueueMode {
    /// Fold it into the running turn at the next tool-result boundary.
    #[default]
    Steer,
    /// Hold it, show one collapsing receipt, and run it (combined) after the turn.
    Queue,
}

impl QueueMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "steer" => Some(Self::Steer),
            "queue" => Some(Self::Queue),
            _ => None,
        }
    }
}

impl From<String> for QueueMode {
    /// Anything other than `queue` reads as `steer`.
    fn from(s: String) -> Self {
        Self::parse(&s).unwrap_or(Self::Steer)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MessagingConfig {
    /// `host:port` for the inbound HTTP listener (webhook + Slack). Loopback by default.
    pub listen: String,
    pub agent: String,
    pub approval: ApprovalMode,
    pub approval_timeout_secs: u64,
    pub turn_timeout_secs: u64,
    /// `steer` (default) or `queue`: what a message sent mid-turn does.
    pub queue_mode: QueueMode,
    /// Turns allowed per conversation per window before it latches shut (0 = no ceiling).
    pub turn_ceiling: u32,
    pub turn_ceiling_window_secs: u64,
    pub webhook: WebhookCfg,
    pub slack: SlackCfg,
    pub telegram: TelegramCfg,
}
impl Default for MessagingConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8787".into(),
            agent: "dev-team".into(),
            approval: ApprovalMode::default(),
            approval_timeout_secs: 300,
            turn_timeout_secs: 900,
            queue_mode: QueueMode::default(),
            turn_ceiling: 90,
            turn_ceiling_window_secs: 3600,
            webhook: WebhookCfg::default(),
            slack: SlackCfg::default(),
            telegram: TelegramCfg::default(),
        }
    }
}

impl MessagingConfig {
    pub fn path() -> std::path::PathBuf {
        crate::paths::home().join("messaging.toml")
    }
    pub fn load() -> Result<Self> {
        Self::load_from(&Self::path())
    }
    pub fn load_from(p: &std::path::Path) -> Result<Self> {
        match std::fs::read_to_string(p) {
            Ok(s) => toml::from_str::<Self>(&s)
                .map(Self::normalized)
                .map_err(|e| anyhow!("{}: {e}", p.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
    /// Fold `telegram.owner_user_id` into the policy: it is the owner and is allowed.
    pub fn normalized(mut self) -> Self {
        let id = self.telegram.owner_user_id.trim().to_string();
        if !id.is_empty() {
            let p = &mut self.telegram.policy;
            if p.owner.is_none() {
                p.owner = Some(id.clone());
            }
            if !p.allow.contains(&id) {
                p.allow.push(id);
            }
        }
        self
    }
    /// Sessions a resume picker offers on `transport`.
    pub fn sessions_limit(&self, transport: &str) -> usize {
        match transport {
            "slack" => self.slack.sessions_limit,
            _ => self.telegram.sessions_limit,
        }
        .clamp(1, 50)
    }
    /// Per-transport policy (webhook has none: its callers are authenticated by token).
    pub fn policy(&self, transport: &str) -> Option<&ChannelPolicyCfg> {
        match transport {
            "slack" => Some(&self.slack.policy),
            "telegram" => Some(&self.telegram.policy),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunking_respects_limit_and_boundaries() {
        let text = format!("{}\n\n{}", "a".repeat(30), "b".repeat(30));
        let c = chunk_text(&text, 40);
        assert_eq!(c.len(), 2);
        assert!(c.iter().all(|s| s.chars().count() <= 40));
        assert_eq!(c[0], "a".repeat(30));
        assert_eq!(chunk_text("short", 100), vec!["short".to_string()]);
        // No boundary at all: hard cut, nothing lost.
        let c = chunk_text(&"z".repeat(100), 30);
        assert_eq!(c.concat().len(), 100);
        assert!(c.iter().all(|s| s.chars().count() <= 30));
    }

    #[test]
    fn chunking_reopens_code_fences() {
        let body = (0..30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!("intro\n```rust\n{body}\n```\noutro");
        let c = chunk_text(&text, 80);
        assert!(c.len() > 2);
        for ch in &c {
            assert_eq!(
                ch.matches("```").count() % 2,
                0,
                "unbalanced fence in {ch:?}"
            );
            assert!(ch.chars().count() <= 80);
        }
        assert!(c[1].starts_with("```rust"));
    }

    #[test]
    fn chunking_is_unicode_safe() {
        let text = "é".repeat(100);
        let c = chunk_text(&text, 30);
        assert_eq!(c.concat().chars().count(), 100);
    }

    #[test]
    fn session_ids_are_namespaced_and_filename_safe() {
        let a = ChatRef::new("slack", "C1", Some("1700.5"));
        let id = session_id_for(&a, 0);
        assert_eq!(id, "slack-C1-1700.5-0");
        assert_ne!(id, session_id_for(&a, 1));
        let evil = ChatRef::new("slack", "../../etc/passwd", None);
        assert!(!session_id_for(&evil, 0).contains('/'));
        let long = ChatRef::new("t", &"x".repeat(300), None);
        assert!(session_id_for(&long, 3).len() <= 80);
        assert_ne!(session_id_for(&long, 3), session_id_for(&long, 4));
    }

    #[test]
    fn config_defaults_and_parse() {
        let c = MessagingConfig::default();
        assert!(!c.slack.policy.enabled && c.slack.policy.allow.is_empty());
        let t = r#"
            approval = "trust-reads"
            [slack]
            enabled = true
            allow = ["U1", "U2"]
            activation = "always"
            [webhook]
            enabled = true
            callback_hosts = ["127.0.0.1"]
        "#;
        let c: MessagingConfig = toml::from_str(t).unwrap();
        assert_eq!(c.approval, ApprovalMode::TrustReads);
        assert!(c.slack.policy.is_allowed("U2") && !c.slack.policy.is_allowed("U3"));
        assert_eq!(c.slack.policy.owner_id(), Some("U1"));
        assert_eq!(c.slack.policy.activation, Activation::Always);
        assert_eq!(c.slack.api_base, "https://slack.com/api");
        assert!(c.policy("webhook").is_none());
    }

    #[test]
    fn ct_eq_works() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "abcd"));
    }
}
