//! M5 settings read straight from `config.toml` tables (`[memory]`, `[skills]`, `[telemetry]`),
//! so the memory/skills/metrics stream does not widen the shared `Config` struct. Missing file,
//! missing table or a wrongly-typed table all read as defaults.
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Read `[name]` from the TOML file at `path` into `T` (defaults on any problem).
pub fn section_from<T: DeserializeOwned + Default>(path: &Path, name: &str) -> T {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.parse::<toml::Table>().ok())
        .and_then(|t| t.get(name).cloned())
        .and_then(|v| v.try_into::<T>().ok())
        .unwrap_or_default()
}

pub fn section<T: DeserializeOwned + Default>(name: &str) -> T {
    section_from(&crate::paths::config_file(), name)
}

/// `[memory]`: embeddings and essential context.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemorySettings {
    /// `local` (deterministic hashing, no network) | `titan` | `cohere` | `off`.
    pub embedding_provider: String,
    /// Bedrock model id; defaults per provider.
    pub embedding_model: Option<String>,
    /// Vector length (local hash and Titan v2 only).
    pub embedding_dim: usize,
    pub embedding_region: Option<String>,
    /// Base URL override (tests, VPC endpoints).
    pub embedding_endpoint: Option<String>,
    /// Cosine floor below which a vector hit is ignored.
    pub semantic_min_score: f32,
    /// Character budget of the always-on essential-context block.
    pub essential_chars: usize,
    /// Unattended retention: sessions idle longer than this many days are moved to the trash
    /// by the daily maintenance pass (0 = keep forever).
    pub history_max_days: i64,
    /// A session idle this many hours is consolidated (daily history + lessons); clamped 0.5..=24.
    pub history_idle_hours: f64,
    /// Rotating memory backup run by the gateway heartbeat.
    pub backup_enabled: bool,
    /// Number of memory backups kept.
    pub backup_keep: usize,
    /// An active session is consolidated once this many messages pile up past its marker (0 = off).
    pub consolidation_threshold: usize,
    /// `false` refuses every memory/lesson create (reads and deletes keep working).
    pub writes_enabled: bool,
    /// `false` refuses every memory/lesson create (nothing may be persisted).
    pub persistence_enabled: bool,
}

impl Default for MemorySettings {
    fn default() -> Self {
        Self {
            embedding_provider: "local".into(),
            embedding_model: None,
            embedding_dim: 256,
            embedding_region: None,
            embedding_endpoint: None,
            semantic_min_score: 0.2,
            essential_chars: 3_000,
            history_max_days: 365,
            history_idle_hours: 3.0,
            backup_enabled: true,
            backup_keep: 5,
            consolidation_threshold: 30,
            writes_enabled: true,
            persistence_enabled: true,
        }
    }
}

impl MemorySettings {
    pub fn load() -> Self {
        let mut s: Self = section("memory");
        if let Ok(p) = std::env::var("DEV_TEAM_EMBEDDINGS") {
            if !p.trim().is_empty() {
                s.embedding_provider = p.trim().to_lowercase();
            }
        }
        s
    }
}

/// Gate for every memory/lesson create: `[memory] writes_enabled` / `persistence_enabled` and the
/// policy `memory_writes` feature. A refusal leaves a SEL row (`writes_disabled`,
/// `persistence_disabled` or `governance_decision`) and a clear error; reads and deletes are never gated.
pub fn check_writes(what: &str) -> anyhow::Result<()> {
    let s = MemorySettings::load();
    match write_refusal(&s, &crate::governance::effective()) {
        None => Ok(()),
        Some((kind, why)) => {
            crate::store::sel::emit_tool(kind, "", "denied", what, Some(&why));
            anyhow::bail!("{what} refused: {why}")
        }
    }
}

fn write_refusal(
    s: &MemorySettings,
    eff: &crate::governance::Effective,
) -> Option<(&'static str, String)> {
    if !s.persistence_enabled {
        Some((
            "persistence_disabled",
            "memory.persistence_enabled is false".into(),
        ))
    } else if !s.writes_enabled {
        Some(("writes_disabled", "memory.writes_enabled is false".into()))
    } else {
        eff.permits_feature("memory_writes")
            .err()
            .map(|e| ("governance_decision", e))
    }
}

/// `[crew_log]`: whole session logs last written more than `retention_days` ago are swept daily
/// unless a process owns them (0 = keep forever).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct CrewLogSettings {
    pub retention_days: i64,
}

impl Default for CrewLogSettings {
    fn default() -> Self {
        Self { retention_days: 90 }
    }
}

impl CrewLogSettings {
    pub fn load() -> Self {
        section("crew_log")
    }
}

/// `[session]` storage knobs read directly from the file.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct SessionStorageSettings {
    /// Archive segments older than this many days are deleted (-1 = keep forever).
    pub archive_retention_days: i64,
}

impl Default for SessionStorageSettings {
    fn default() -> Self {
        Self {
            archive_retention_days: 30,
        }
    }
}

impl SessionStorageSettings {
    pub fn load() -> Self {
        section("session")
    }
}

/// `[skills]`: automatic skill synthesis.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct SkillSettings {
    /// Opt-in: mine consolidated sessions for repeated patterns.
    pub auto_create_from_sessions: bool,
    /// New candidates stage for approval (`false` publishes prose-only NEW ones directly).
    pub approval_required: bool,
    /// A session needs at least this many tool calls to be mined.
    pub auto_min_tool_calls: usize,
    /// A pattern must recur in at least this many sessions.
    pub auto_min_sessions: usize,
    /// Jaccard overlap on description words at or above which a candidate is a duplicate.
    pub auto_similarity_threshold: f64,
    pub max_auto_skills: usize,
    pub stale_after_days: i64,
    pub archive_after_days: i64,
    pub pending_ttl_days: i64,
}

impl Default for SkillSettings {
    fn default() -> Self {
        Self {
            auto_create_from_sessions: false,
            approval_required: true,
            auto_min_tool_calls: 5,
            auto_min_sessions: 3,
            auto_similarity_threshold: 0.85,
            max_auto_skills: 100,
            stale_after_days: 30,
            archive_after_days: 90,
            pending_ttl_days: 30,
        }
    }
}

impl SkillSettings {
    pub fn load() -> Self {
        section("skills")
    }
}

/// `[telemetry]`: local-only metrics recording (nothing is ever sent anywhere).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct TelemetrySettings {
    pub enabled: bool,
    pub retention_days: i64,
    pub max_total_mb: u64,
}

impl Default for TelemetrySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: 30,
            max_total_mb: 100,
        }
    }
}

impl TelemetrySettings {
    /// Settings with the environment pins applied (`DO_NOT_TRACK`, `DEV_TEAM_TELEMETRY=0`).
    pub fn load() -> Self {
        let mut s: Self = section("telemetry");
        if env_pin().is_some() {
            s.enabled = false;
        }
        s
    }
}

/// Name of the environment variable that forces recording off, if one is set.
pub fn env_pin() -> Option<&'static str> {
    let on = |k: &str| {
        std::env::var(k)
            .map(|v| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false)
    };
    if on("DO_NOT_TRACK") {
        return Some("DO_NOT_TRACK");
    }
    if let Ok(v) = std::env::var("DEV_TEAM_TELEMETRY") {
        if matches!(
            v.trim().to_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ) {
            return Some("DEV_TEAM_TELEMETRY");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_overrides() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        let m: MemorySettings = section_from(&p, "memory");
        assert_eq!(m, MemorySettings::default());
        std::fs::write(
            &p,
            "[memory]\nembedding_provider=\"titan\"\nessential_chars=10\n[skills]\nauto_create_from_sessions=true\n[telemetry]\nretention_days=\"bad\"\n",
        )
        .unwrap();
        let m: MemorySettings = section_from(&p, "memory");
        assert_eq!(m.embedding_provider, "titan");
        assert_eq!(m.essential_chars, 10);
        assert_eq!(m.embedding_dim, 256);
        let s: SkillSettings = section_from(&p, "skills");
        assert!(s.auto_create_from_sessions && s.approval_required);
        // wrongly typed table reads as defaults
        let t: TelemetrySettings = section_from(&p, "telemetry");
        assert_eq!(t, TelemetrySettings::default());
    }
}

#[cfg(test)]
mod write_gate_tests {
    use super::*;

    #[test]
    fn each_switch_refuses_writes_with_its_own_audit_kind() {
        let open = crate::governance::Effective::open();
        let mut s = MemorySettings::default();
        assert!(write_refusal(&s, &open).is_none());
        s.writes_enabled = false;
        assert_eq!(write_refusal(&s, &open).unwrap().0, "writes_disabled");
        s.writes_enabled = true;
        s.persistence_enabled = false;
        assert_eq!(write_refusal(&s, &open).unwrap().0, "persistence_disabled");
        let parsed: MemorySettings = toml::from_str("writes_enabled = false").unwrap();
        assert!(!parsed.writes_enabled && parsed.persistence_enabled);
    }

    #[test]
    fn policy_can_disable_memory_writes() {
        let spec = crate::governance::Spec::parse("[memory_writes]\nenabled = false\n").unwrap();
        let layer = crate::governance::Layer::compile("t", spec, None).unwrap();
        let eff = crate::governance::Effective::open().narrowed(std::sync::Arc::new(layer));
        let r = write_refusal(&MemorySettings::default(), &eff).unwrap();
        assert_eq!(r.0, "governance_decision");
    }
}
