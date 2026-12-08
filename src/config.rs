//! `~/.dev-team/config.toml` with environment overrides.
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Model backend; `bedrock` (Bedrock Converse) is the only one.
    pub backend: String,
    pub model: Option<String>,
    pub region: Option<String>,
    pub profile: Option<String>,
    /// "ask" | "auto" | "readonly".
    pub approval_mode: String,
    pub max_iterations: u32,
    /// Compact history when transcript chars exceed this.
    pub compaction_threshold: usize,
    /// Models tried in order after the active model exhausts its retry budget on a transient
    /// error (throttle, overload, timeout, 5xx).
    pub fallback_models: Vec<String>,
    /// Retry a declined interactive message once on this model ("" = off, "auto" = first
    /// `fallback_models` entry that differs from the active model, or a model id).
    pub refusal_fallback_model: String,
    /// Default reasoning effort: low | medium | high | max | off (`DEV_TEAM_EFFORT` still applies
    /// when this is unset).
    pub effort: Option<String>,
    /// Default memory mode for new sessions: persistent | incognito | temporary.
    pub default_memory_mode: String,
    /// Abort a model request / silent child after this many seconds of inactivity (0 or unset = off).
    pub idle_timeout_secs: Option<u64>,
    /// Global MCP servers keyed by name (`[mcp_servers.<name>]`; same shape as `.mcp.json` entries).
    pub mcp_servers: std::collections::BTreeMap<String, serde_json::Value>,
    /// Stop spawning an MCP server after this many consecutive failed probes under one launch (0 = off).
    pub mcp_quarantine_after: u32,
    /// Per-server `mcp probe` budget in seconds (clamped 5..=120; stdio servers get 4x).
    pub mcp_probe_timeout_secs: u64,
    /// `[optimizer]`: prompt rewrite settings.
    pub optimizer: OptimizerCfg,
    /// Print the per-turn stats footer (duration, tokens, cost, context, model).
    pub show_turn_stats: bool,
    /// Estimate a likely prompt-cache rebuild from the idle gap since the previous turn.
    pub turn_cache_estimate: bool,
    /// Ring the terminal bell when an interactive turn hands control back (see `chime.rs`).
    pub chime: bool,
    /// Generate an intent-level session summary after turns (off by default: it spends tokens).
    pub session_summary: bool,
    /// Bedrock: use ConverseStream (live text deltas). Off = plain Converse. Models that
    /// reject streaming fall back to plain Converse automatically.
    pub bedrock_streaming: bool,
    /// `[memory]` (embeddings, retention, backup); see `memcfg.rs`.
    pub memory: crate::memcfg::MemorySettings,
    /// `[heartbeat]`: unattended periodic tasks.
    pub heartbeat: HeartbeatCfg,
    /// `[agent]`: subagent limits and completion events.
    pub agent: AgentCfg,
    /// `[session]`: turn recovery behaviour.
    pub session: SessionCfg,
    /// `[taskrunner]`: verification and run limits.
    pub taskrunner: TaskrunnerCfg,
    /// `[notifications]`: sinks, minimum priority, mute and quiet hours.
    pub notifications: NotificationsCfg,
    /// `[monitoring]`: monitor loops and forge hosts.
    pub monitoring: MonitoringCfg,
    /// `[cron_history]`: run-history retention.
    pub cron_history: CronHistoryCfg,
    /// `[gateway]`: public URL and extra allowed origins of the dashboard gateway.
    pub gateway: crate::httpgw::origin::GatewayCfg,
}

/// `[monitoring]` config keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitoringCfg {
    /// Steer agents to the structured `monitor_watch` provider before a free-form loop.
    pub prefer_structured_arming: bool,
    /// Runtime budget of a `monitor_start` loop (default 7 days, capped at 30 days).
    pub max_runtime_secs: u64,
    /// Self-managed GitLab hosts a merge-request URL may name (gitlab.com is always allowed).
    pub gitlab_hosts: Vec<String>,
}

pub const MONITOR_RUNTIME_DEFAULT_SECS: u64 = 7 * 86_400;
pub const MONITOR_RUNTIME_MAX_SECS: u64 = 30 * 86_400;

impl Default for MonitoringCfg {
    fn default() -> Self {
        Self {
            prefer_structured_arming: true,
            max_runtime_secs: MONITOR_RUNTIME_DEFAULT_SECS,
            gitlab_hosts: vec![],
        }
    }
}

/// `[cron_history]` config keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CronHistoryCfg {
    /// Rows kept per job (trimmed on every append).
    pub max_records_per_job: u64,
    /// Rows kept across all jobs.
    pub max_index_records: u64,
}

impl Default for CronHistoryCfg {
    fn default() -> Self {
        Self {
            max_records_per_job: 100,
            max_index_records: 1000,
        }
    }
}

/// `[notifications]` config keys (the `DEV_TEAM_NOTIFY_*` env vars still override webhook / os).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsCfg {
    /// http(s) URL that receives each delivered note as JSON ("" = none).
    pub webhook: String,
    /// Desktop toast for default/critical notes.
    pub os: bool,
    /// Lowest priority that reaches toast/webhook/chat sinks: passive | default | critical
    /// (the inbox always records everything).
    pub min_priority: String,
    /// RFC 3339 instant until which every sink is muted (set by `notify mute`).
    pub mute_until: String,
    /// `HH:MM-HH:MM` local window in which only critical notes leave the inbox ("" = none).
    pub quiet_hours: String,
    /// Chat sinks that DM the configured owner: `slack`, `telegram`.
    pub sinks: Vec<String>,
}

impl Default for NotificationsCfg {
    fn default() -> Self {
        Self {
            webhook: String::new(),
            os: true,
            min_priority: "passive".into(),
            mute_until: String::new(),
            quiet_hours: String::new(),
            sinks: vec![],
        }
    }
}

/// `[taskrunner]` config keys (`taskrunner.rs` reads the same table straight from the file).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskrunnerCfg {
    /// Steps of an independent wave that may run at once.
    pub max_parallel_steps: u64,
    /// argv (no shell) run in the work directory after every step; exit 0 verifies the step.
    pub test_command: Vec<String>,
    /// A step passes only when `test_command` exited 0; a run with nothing to run fails up front.
    pub require_verification: bool,
    /// Tokens (input + output) a run may spend across its steps; 0 = unlimited.
    pub token_budget: u64,
    /// Wall-clock limit of one run in seconds; 0 = unlimited.
    pub run_timeout_secs: u64,
    /// Seconds without agent activity before a step turn is cancelled and retried (warns at
    /// half); 0 = off.
    pub stall_secs: u64,
    /// Steps a run may hold in total; a replan that would pass it is refused.
    pub max_total_steps: u64,
    /// Background runs that may be in flight at once.
    pub max_concurrent_runs: u64,
}

impl Default for TaskrunnerCfg {
    fn default() -> Self {
        Self {
            max_parallel_steps: 1,
            test_command: vec![],
            require_verification: false,
            token_budget: 0,
            run_timeout_secs: 0,
            stall_secs: 1800,
            max_total_steps: 50,
            max_concurrent_runs: 3,
        }
    }
}

/// `[optimizer]` config keys (see `optimizer.rs`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OptimizerCfg {
    /// Replacement rewrite rules (capped at 4000 chars; blank = built-in).
    pub instructions: String,
    /// Model pin for the rewrite.
    pub model: Option<String>,
    /// Reasoning effort for the rewrite (low | medium | high).
    pub effort: Option<String>,
    /// Optimize Before Sending: the first Enter rewrites the draft in place, the second sends.
    pub before_send: bool,
}

/// `[agent]` config keys (subagent runs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentCfg {
    /// Wall-clock cap for one background child (0 = default 10800; clamped 60..=86400).
    pub subagent_timeout_secs: u64,
    /// Concurrent child cap (0 = auto, up to `subagent_auto_max`; otherwise at least 3).
    pub max_subagents: u32,
    pub subagent_auto_max: u32,
    /// Do not start a child while less memory than this (GB) is free.
    pub spawn_min_memory_gb: f64,
    /// Seconds a finished run's `result.txt` is kept after completion.
    pub subagent_result_ttl_secs: u64,
    /// Which part of a long child result the completion event carries: head | tail | both.
    pub completion_keep: String,
    /// Characters of the result copied into the completion event (0 disables the event).
    pub completion_keep_chars: usize,
    /// Default wall-clock ceiling for a workflow run (clamped 60..=21600).
    pub workflow_run_timeout_secs: u64,
    /// Model per background role: `background`, `subagent`, `subagent_light`, `optimizer`.
    pub role_models: std::collections::BTreeMap<String, String>,
    /// Reasoning effort per background role (same keys).
    pub role_efforts: std::collections::BTreeMap<String, String>,
    /// What a child inherits of the parent's memory: `full` (default) | `shadow` (reads, but its
    /// own remember/learn are discarded) | `withhold` (none).
    pub subagent_memory: String,
    /// Default turn cap of a child (1..=1000).
    pub subagent_max_turns: u32,
    /// Run `light` children on the `subagent_light` role model/effort.
    pub subagent_light_tier: bool,
    /// Light children also drop memory, lessons and project instructions.
    pub subagent_light_lean_context: bool,
    /// A child's `cwd` must lie under one of these directories (empty = only the parent's cwd tree).
    pub subagent_cwd_allowed_roots: Vec<String>,
    /// A running child with no stream activity this long is flagged `stalled` (0 = off).
    pub subagent_stall_idle_secs: u64,
    /// Seconds between child starts.
    pub subagent_spawn_stagger_secs: f64,
    /// Longest a child waits for memory admission before starting anyway (0 = forever).
    pub subagent_queue_max_wait_secs: u64,
    /// Percent of total memory kept free by the start-price memory model.
    pub subagent_mem_buffer_pct: f64,
    /// Assumed memory cost (GB) of one child in the start-price memory model.
    pub subagent_cost_gb: f64,
    /// Agent a new session starts with when none is named (`dev-team agent pin`).
    pub default_agent: Option<String>,
    /// Per-turn spend cap in USD (0 = off).
    pub max_cost_usd: f64,
    /// Default and ceiling (seconds) of one bash call.
    pub bash_timeout_s: u64,
    pub bash_max_timeout_s: u64,
    /// Characters of one tool result kept before the middle is cut.
    pub tool_output_max_chars: usize,
    /// Append the one-line `[meter]` to each tool-result message.
    pub meter: bool,
    /// Context share (0-1) at which old tool results are stubbed; 0 turns stubbing off.
    pub prune_at_pct: f64,
    /// Context share (0-1) at which the history is summarized in-loop; 0 turns it off.
    pub compact_at_pct: f64,
    /// Tokens kept free of the window; caps the compaction threshold.
    pub reserve_tokens: u64,
    /// Newest tool results left unstubbed.
    pub keep_recent_results: usize,
    /// Keep the system prompt identical across turns (per-query context rides in the user message).
    pub static_system: bool,
    /// Run batches of read-only tool calls concurrently.
    pub parallel_tools: bool,
    /// `full` (every tool advertised) | `lean` (a small core set, the rest via `tool_search`).
    pub tools: String,
    /// Pack or tool names kept advertised in lean mode.
    pub tools_extra: Vec<String>,
    /// Defer MCP tools behind `tool_search`.
    pub tool_search: bool,
    /// Defer only when a turn carries more than this many tools.
    pub tool_search_threshold: usize,
    pub tool_search_max_results: usize,
}

impl Default for AgentCfg {
    fn default() -> Self {
        Self {
            subagent_timeout_secs: 10_800,
            max_subagents: 0,
            subagent_auto_max: 32,
            spawn_min_memory_gb: 2.0,
            subagent_result_ttl_secs: 3600,
            completion_keep: "head".into(),
            completion_keep_chars: 3000,
            workflow_run_timeout_secs: 3600,
            role_models: Default::default(),
            role_efforts: Default::default(),
            subagent_memory: "full".into(),
            subagent_max_turns: 1000,
            subagent_light_tier: false,
            subagent_light_lean_context: false,
            subagent_cwd_allowed_roots: Vec::new(),
            subagent_stall_idle_secs: 120,
            subagent_spawn_stagger_secs: 0.25,
            subagent_queue_max_wait_secs: 30,
            subagent_mem_buffer_pct: 10.0,
            subagent_cost_gb: 0.5,
            default_agent: None,
            max_cost_usd: 0.0,
            bash_timeout_s: 120,
            bash_max_timeout_s: 600,
            tool_output_max_chars: 30_000,
            meter: true,
            prune_at_pct: 0.35,
            compact_at_pct: 0.60,
            reserve_tokens: 16_384,
            keep_recent_results: 6,
            static_system: false,
            parallel_tools: true,
            tools: "full".into(),
            tools_extra: Vec::new(),
            tool_search: false,
            tool_search_threshold: crate::tool_search::DEFAULT_THRESHOLD,
            tool_search_max_results: crate::tool_search::DEFAULT_MAX_RESULTS,
        }
    }
}

/// `[session]` config keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionCfg {
    /// Nudge the model to continue after an empty reply.
    pub empty_response_auto_continue: bool,
    pub empty_response_max_continues: u32,
}

impl Default for SessionCfg {
    fn default() -> Self {
        Self {
            empty_response_auto_continue: true,
            empty_response_max_continues: 1,
        }
    }
}

/// `[heartbeat]` config keys (the `DEV_TEAM_HEARTBEAT_*` env vars still override).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeartbeatCfg {
    /// Seconds between beats (0 disables).
    pub interval: u64,
    /// Where an untagged task's report goes: "inbox" or "messaging".
    pub default_deliver: String,
    pub keep_backoff: bool,
    pub task_timeout_secs: u64,
}

impl Default for HeartbeatCfg {
    fn default() -> Self {
        Self {
            interval: 60,
            default_deliver: "inbox".into(),
            keep_backoff: false,
            task_timeout_secs: 1800,
        }
    }
}

/// Error for a configured `claude` backend (removed).
pub const CLAUDE_REMOVED: &str = "the claude backend was removed; use backend = \"bedrock\"";

/// Accept only backends that exist; `claude` gets its own removal message.
pub fn check_backend(name: &str) -> Result<()> {
    match name {
        "bedrock" => Ok(()),
        "claude" => anyhow::bail!(CLAUDE_REMOVED),
        other => anyhow::bail!("unknown backend `{other}`; use backend = \"bedrock\""),
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            backend: "bedrock".into(),
            model: None,
            region: None,
            profile: None,
            approval_mode: "ask".into(),
            max_iterations: 40,
            compaction_threshold: 200_000,
            fallback_models: Vec::new(),
            refusal_fallback_model: String::new(),
            effort: None,
            default_memory_mode: "persistent".into(),
            idle_timeout_secs: None,
            mcp_servers: Default::default(),
            mcp_quarantine_after: 3,
            mcp_probe_timeout_secs: 15,
            optimizer: Default::default(),
            show_turn_stats: true,
            turn_cache_estimate: false,
            chime: false,
            session_summary: false,
            bedrock_streaming: true,
            memory: Default::default(),
            heartbeat: Default::default(),
            agent: Default::default(),
            session: Default::default(),
            taskrunner: Default::default(),
            notifications: Default::default(),
            monitoring: Default::default(),
            cron_history: Default::default(),
            gateway: Default::default(),
        }
    }
}

impl Config {
    /// Load from a file (missing -> defaults). No env overrides.
    pub fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => Ok(toml::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Default location plus env overrides.
    pub fn load() -> Result<Self> {
        let mut c = Self::load_from(&crate::paths::config_file())?;
        c.apply_env(|k| std::env::var(k).ok());
        Ok(c)
    }

    /// Env overrides: DEV_TEAM_BACKEND, DEV_TEAM_MODEL, AWS_REGION, AWS_PROFILE (only if unset),
    /// DEV_TEAM_APPROVAL_MODE, DEV_TEAM_MAX_ITERATIONS, DEV_TEAM_COMPACTION_THRESHOLD.
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) {
        let nz = |k: &str| get(k).filter(|v| !v.is_empty());
        if let Some(v) = nz("DEV_TEAM_BACKEND") {
            self.backend = v;
        }
        if let Some(v) = nz("DEV_TEAM_MODEL") {
            self.model = Some(v);
        }
        if let Some(v) = nz("AWS_REGION").or_else(|| nz("AWS_DEFAULT_REGION")) {
            if self.region.is_none() {
                self.region = Some(v);
            }
        }
        if let Some(v) = nz("AWS_PROFILE") {
            if self.profile.is_none() {
                self.profile = Some(v);
            }
        }
        if let Some(v) = nz("DEV_TEAM_APPROVAL_MODE") {
            self.approval_mode = v;
        }
        if let Some(v) = nz("DEV_TEAM_MAX_ITERATIONS").and_then(|v| v.parse().ok()) {
            self.max_iterations = v;
        }
        if let Some(v) = nz("DEV_TEAM_COMPACTION_THRESHOLD").and_then(|v| v.parse().ok()) {
            self.compaction_threshold = v;
        }
        if let Some(v) = nz("DEV_TEAM_FALLBACK_MODELS") {
            self.fallback_models = v
                .split(',')
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect();
        }
        if let Some(v) = nz("DEV_TEAM_REFUSAL_FALLBACK_MODEL") {
            self.refusal_fallback_model = v;
        }
        if let Some(v) = nz("DEV_TEAM_DEFAULT_MEMORY_MODE") {
            self.default_memory_mode = v;
        }
        if let Some(v) = nz("DEV_TEAM_CHIME") {
            self.chime = matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on");
        }
        if let Some(v) = nz("DEV_TEAM_SESSION_SUMMARY") {
            self.session_summary = matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on");
        }
        if let Some(v) = nz("DEV_TEAM_BEDROCK_STREAMING") {
            self.bedrock_streaming =
                !matches!(v.to_lowercase().as_str(), "0" | "off" | "false" | "no");
        }
        if let Some(v) = nz("DEV_TEAM_IDLE_TIMEOUT_SECS").and_then(|v| v.parse::<u64>().ok()) {
            self.idle_timeout_secs = Some(v);
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        crate::store::atomic_write(path, toml::to_string_pretty(self)?.as_bytes())
    }
    pub fn save(&self) -> Result<()> {
        self.save_to(&crate::paths::config_file())
    }

    pub fn validate(&self) -> Result<()> {
        check_backend(&self.backend)?;
        anyhow::ensure!(
            matches!(self.approval_mode.as_str(), "ask" | "auto" | "readonly"),
            "approval_mode must be ask, auto or readonly"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_partial_env_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        assert_eq!(Config::load_from(&p).unwrap(), Config::default());
        std::fs::write(&p, "backend = \"bedrock\"\nregion = \"us-west-2\"\n").unwrap();
        let mut c = Config::load_from(&p).unwrap();
        assert_eq!(c.backend, "bedrock");
        assert_eq!(c.max_iterations, 40);
        c.apply_env(|k| match k {
            "AWS_REGION" => Some("eu-west-1".into()),
            "DEV_TEAM_MODEL" => Some("m".into()),
            "DEV_TEAM_MAX_ITERATIONS" => Some("7".into()),
            _ => None,
        });
        assert_eq!(c.region.as_deref(), Some("us-west-2"));
        assert_eq!(c.model.as_deref(), Some("m"));
        assert_eq!(c.max_iterations, 7);
        c.save_to(&p).unwrap();
        assert_eq!(Config::load_from(&p).unwrap(), c);
        c.validate().unwrap();
    }

    #[test]
    fn removed_dead_keys_are_not_serialised_and_old_files_still_load() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        std::fs::write(
            &p,
            "[session]\nmax_tokens_auto_continue = true\n[optimizer]\nbefore_send = true\n",
        )
        .unwrap();
        let c = Config::load_from(&p).unwrap();
        let out = toml::to_string(&c).unwrap();
        assert!(!out.contains("max_tokens_auto_continue"));
    }

    #[test]
    fn fallback_and_idle_env() {
        let mut c = Config::default();
        assert!(c.fallback_models.is_empty() && c.idle_timeout_secs.is_none());
        c.apply_env(|k| match k {
            "DEV_TEAM_FALLBACK_MODELS" => Some("a, b,,c".into()),
            "DEV_TEAM_IDLE_TIMEOUT_SECS" => Some("90".into()),
            _ => None,
        });
        assert_eq!(c.fallback_models, vec!["a", "b", "c"]);
        assert_eq!(c.idle_timeout_secs, Some(90));
    }
}
