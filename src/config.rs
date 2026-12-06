//! `~/.dev-team/config.toml` with environment overrides.
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// "bedrock" or "claude".
    pub backend: String,
    pub model: Option<String>,
    pub region: Option<String>,
    pub profile: Option<String>,
    /// "ask" | "auto" | "readonly".
    pub approval_mode: String,
    pub max_iterations: u32,
    /// Compact history when transcript chars exceed this.
    pub compaction_threshold: usize,
    pub claude_bin: String,
    /// Models tried in order after the active model exhausts its retry budget on a transient
    /// error (throttle, overload, timeout, 5xx).
    pub fallback_models: Vec<String>,
    /// Abort a model request / silent child after this many seconds of inactivity (0 or unset = off).
    pub idle_timeout_secs: Option<u64>,
    /// Global MCP servers keyed by name (`[mcp_servers.<name>]`; same shape as `.mcp.json` entries).
    pub mcp_servers: std::collections::BTreeMap<String, serde_json::Value>,
    /// Stop spawning an MCP server after this many consecutive failed probes under one launch (0 = off).
    pub mcp_quarantine_after: u32,
    /// Ring the terminal bell when an interactive turn hands control back (see `chime.rs`).
    pub chime: bool,
    /// Generate an intent-level session summary after turns (off by default: it spends tokens).
    pub session_summary: bool,
    /// Bedrock: use ConverseStream (live text deltas). Off = plain Converse. Models that
    /// reject streaming fall back to plain Converse automatically.
    pub bedrock_streaming: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            backend: "claude".into(),
            model: None,
            region: None,
            profile: None,
            approval_mode: "ask".into(),
            max_iterations: 40,
            compaction_threshold: 200_000,
            claude_bin: "claude".into(),
            fallback_models: Vec::new(),
            idle_timeout_secs: None,
            mcp_servers: Default::default(),
            mcp_quarantine_after: 3,
            chime: false,
            session_summary: false,
            bedrock_streaming: true,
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
    /// DEV_TEAM_APPROVAL_MODE, DEV_TEAM_MAX_ITERATIONS, DEV_TEAM_COMPACTION_THRESHOLD, DEV_TEAM_CLAUDE_BIN.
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
        if let Some(v) = nz("DEV_TEAM_CLAUDE_BIN") {
            self.claude_bin = v;
        }
        if let Some(v) = nz("DEV_TEAM_FALLBACK_MODELS") {
            self.fallback_models = v
                .split(',')
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect();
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
        anyhow::ensure!(
            matches!(self.backend.as_str(), "bedrock" | "claude"),
            "backend must be bedrock or claude"
        );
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
