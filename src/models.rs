//! Model registry: known Bedrock Claude models, aliases, context windows, capabilities, pricing.
//!
//! Resolution rules (`resolve`):
//! - an alias (`sonnet`, `opus`, `haiku`, `sonnet-4.5`, ...) or canonical key maps to the
//!   cross-region inference profile id for the configured region (`us.anthropic....`);
//! - a full id (with or without an inference-profile prefix) or an ARN passes through unchanged,
//!   while still being looked up for capabilities/pricing;
//! - anything unknown passes through with no `ModelInfo` (capabilities are then "unknown": no
//!   thinking, no caching).
//!
//! A user overlay at `$DEV_TEAM_HOME/models.json` (array of `ModelInfo`) can add or replace rows.
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Reasoning effort levels. `Default` means "do not send anything".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Max,
}

impl Effort {
    /// Parse a user spelling. `Ok(None)` for "off"/"default"/"none"/"" (no effort requested).
    pub fn parse(s: &str) -> Result<Option<Effort>, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "off" | "none" | "default" | "auto" => Ok(None),
            "low" | "minimal" => Ok(Some(Effort::Low)),
            "medium" | "med" => Ok(Some(Effort::Medium)),
            "high" => Ok(Some(Effort::High)),
            "max" | "xhigh" | "ultra" => Ok(Some(Effort::Max)),
            o => Err(format!(
                "unknown effort '{o}' (use low, medium, high, max or off)"
            )),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Max => "max",
        }
    }
    /// Extended-thinking token budget for models that take `thinking.budget_tokens`.
    pub fn thinking_budget(self) -> u32 {
        match self {
            Effort::Low => 2_048,
            Effort::Medium => 8_192,
            Effort::High => 16_384,
            Effort::Max => 32_768,
        }
    }
    /// Value for the native `output_config.effort` field (which has no "max" level on Bedrock).
    pub fn native_level(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High | Effort::Max => "high",
        }
    }
}

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl Pricing {
    const fn new(input: f64, output: f64) -> Self {
        // Anthropic list: cache read 0.1x, 5-minute cache write 1.25x input.
        Pricing {
            input,
            output,
            cache_read: input * 0.1,
            cache_write: input * 1.25,
        }
    }
    pub fn cost(&self, input: u64, output: u64, cache_read: u64, cache_write: u64) -> f64 {
        (input as f64 * self.input
            + output as f64 * self.output
            + cache_read as f64 * self.cache_read
            + cache_write as f64 * self.cache_write)
            / 1_000_000.0
    }
}

/// How a model takes reasoning effort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffortMode {
    /// No reasoning controls.
    None,
    /// Extended thinking with `thinking.budget_tokens` derived from the effort level.
    Thinking,
    /// Native `output_config.effort` (Opus 4.5+).
    Native,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Canonical key, e.g. `sonnet-4.5`.
    pub key: String,
    pub display: String,
    /// Bedrock base model id (no inference-profile prefix).
    pub base_id: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Context window in tokens.
    pub window: u64,
    pub max_output: u32,
    pub effort: EffortMode,
    pub caching: bool,
    pub pricing: Pricing,
    #[serde(default)]
    pub default: bool,
    /// Needs Bedrock's 1M-context beta (`context-1m-2025-08-07`).
    #[serde(default)]
    pub window_1m: bool,
    /// Served through the `global.` inference profile whatever the region.
    #[serde(default)]
    pub global_profile: bool,
}

impl ModelInfo {
    pub fn supports_effort(&self) -> bool {
        self.effort != EffortMode::None
    }
}

#[allow(clippy::too_many_arguments)]
fn m(
    key: &str,
    display: &str,
    base: &str,
    aliases: &[&str],
    window: u64,
    max_output: u32,
    effort: EffortMode,
    caching: bool,
    pricing: Pricing,
    default: bool,
) -> ModelInfo {
    ModelInfo {
        key: key.into(),
        display: display.into(),
        base_id: base.into(),
        aliases: aliases.iter().map(|s| s.to_string()).collect(),
        window,
        max_output,
        effort,
        caching,
        pricing,
        default,
        window_1m: false,
        global_profile: false,
    }
}

/// A newer row: `global.` profile, optionally the 1M-context beta.
fn g(mut mi: ModelInfo, one_m: bool) -> ModelInfo {
    mi.global_profile = true;
    mi.window_1m = one_m;
    mi
}

/// Built-in rows (default first).
pub fn builtin() -> Vec<ModelInfo> {
    use EffortMode::*;
    vec![
        m(
            "sonnet-4.5",
            "Claude Sonnet 4.5",
            "anthropic.claude-sonnet-4-5-20250929-v1:0",
            &["sonnet", "claude-sonnet-4.5", "claude-sonnet-4-5"],
            200_000,
            64_000,
            Thinking,
            true,
            Pricing::new(3.0, 15.0),
            false,
        ),
        m(
            "opus-4.5",
            "Claude Opus 4.5",
            "anthropic.claude-opus-4-5-20251101-v1:0",
            &["opus", "claude-opus-4.5", "claude-opus-4-5"],
            200_000,
            64_000,
            Native,
            true,
            Pricing::new(5.0, 25.0),
            false,
        ),
        m(
            "haiku-4.5",
            "Claude Haiku 4.5",
            "anthropic.claude-haiku-4-5-20251001-v1:0",
            &["haiku", "claude-haiku-4.5", "claude-haiku-4-5"],
            200_000,
            64_000,
            Thinking,
            true,
            Pricing::new(1.0, 5.0),
            false,
        ),
        m(
            "opus-4.1",
            "Claude Opus 4.1",
            "anthropic.claude-opus-4-1-20250805-v1:0",
            &["claude-opus-4.1", "claude-opus-4-1"],
            200_000,
            32_000,
            Thinking,
            true,
            Pricing::new(15.0, 75.0),
            false,
        ),
        m(
            "opus-4",
            "Claude Opus 4",
            "anthropic.claude-opus-4-20250514-v1:0",
            &["claude-opus-4"],
            200_000,
            32_000,
            Thinking,
            true,
            Pricing::new(15.0, 75.0),
            false,
        ),
        m(
            "sonnet-4",
            "Claude Sonnet 4",
            "anthropic.claude-sonnet-4-20250514-v1:0",
            &["claude-sonnet-4"],
            200_000,
            64_000,
            Thinking,
            true,
            Pricing::new(3.0, 15.0),
            false,
        ),
        m(
            "sonnet-3.7",
            "Claude 3.7 Sonnet",
            "anthropic.claude-3-7-sonnet-20250219-v1:0",
            &["claude-3.7-sonnet", "claude-3-7-sonnet"],
            200_000,
            64_000,
            Thinking,
            true,
            Pricing::new(3.0, 15.0),
            false,
        ),
        m(
            "haiku-3.5",
            "Claude 3.5 Haiku",
            "anthropic.claude-3-5-haiku-20241022-v1:0",
            &["claude-3.5-haiku", "claude-3-5-haiku"],
            200_000,
            8_192,
            None,
            true,
            Pricing::new(0.8, 4.0),
            false,
        ),
        g(
            m(
                "opus-4.8-1m",
                "Claude Opus 4.8 (1M)",
                "anthropic.claude-opus-4-8",
                &["claude-opus-4.8", "claude-opus-4-8[1m]", "opus-4.8[1m]"],
                1_000_000,
                128_000,
                Native,
                true,
                Pricing::new(5.0, 25.0),
                false,
            ),
            true,
        ),
        g(
            m(
                "opus-4.8",
                "Claude Opus 4.8",
                "anthropic.claude-opus-4-8",
                &["claude-opus-4-8"],
                200_000,
                128_000,
                Native,
                true,
                Pricing::new(5.0, 25.0),
                false,
            ),
            false,
        ),
        g(
            m(
                "opus-4.7-1m",
                "Claude Opus 4.7 (1M)",
                "anthropic.claude-opus-4-7",
                &["claude-opus-4.7", "claude-opus-4-7[1m]", "opus-4.7[1m]"],
                1_000_000,
                128_000,
                Native,
                true,
                Pricing::new(5.0, 25.0),
                false,
            ),
            true,
        ),
        g(
            m(
                "opus-4.7",
                "Claude Opus 4.7",
                "anthropic.claude-opus-4-7",
                &["claude-opus-4-7"],
                200_000,
                128_000,
                Native,
                true,
                Pricing::new(5.0, 25.0),
                false,
            ),
            false,
        ),
        g(
            m(
                "opus-4.6-1m",
                "Claude Opus 4.6 (1M)",
                "anthropic.claude-opus-4-6-v1",
                &["claude-opus-4.6", "claude-opus-4-6[1m]", "opus-4.6[1m]"],
                1_000_000,
                128_000,
                Native,
                true,
                Pricing::new(5.0, 25.0),
                false,
            ),
            true,
        ),
        g(
            m(
                "opus-4.6",
                "Claude Opus 4.6",
                "anthropic.claude-opus-4-6-v1",
                &["claude-opus-4-6", "claude-opus-4-6-v1"],
                200_000,
                128_000,
                Native,
                true,
                Pricing::new(5.0, 25.0),
                false,
            ),
            false,
        ),
        g(
            m(
                "sonnet-4.6-1m",
                "Claude Sonnet 4.6 (1M)",
                "anthropic.claude-sonnet-4-6",
                &[
                    "claude-sonnet-4.6",
                    "claude-sonnet-4-6[1m]",
                    "sonnet-4.6[1m]",
                ],
                1_000_000,
                64_000,
                Native,
                true,
                Pricing::new(3.0, 15.0),
                false,
            ),
            true,
        ),
        g(
            m(
                "opus-5.5-1m",
                "Claude Opus 5.5 (1M)",
                "anthropic.claude-opus-5-5",
                &[
                    "opus-5.5",
                    "opus-5-5",
                    "claude-opus-5.5",
                    "claude-opus-5-5",
                    "claude-opus-5-5[1m]",
                ],
                1_000_000,
                128_000,
                Native,
                true,
                Pricing::new(5.0, 25.0),
                false,
            ),
            true,
        ),
        g(
            m(
                "sonnet-5.5-1m",
                "Claude Sonnet 5.5 (1M)",
                "anthropic.claude-sonnet-5-5",
                &[
                    "sonnet-5.5",
                    "sonnet-5-5",
                    "claude-sonnet-5.5",
                    "claude-sonnet-5-5",
                    "claude-sonnet-5-5[1m]",
                ],
                1_000_000,
                64_000,
                Native,
                true,
                Pricing::new(3.0, 15.0),
                true,
            ),
            true,
        ),
        g(
            m(
                "haiku-5.5-1m",
                "Claude Haiku 5.5 (1M)",
                "anthropic.claude-haiku-5-5",
                &[
                    "haiku-5.5",
                    "haiku-5-5",
                    "claude-haiku-5.5",
                    "claude-haiku-5-5",
                    "claude-haiku-5-5[1m]",
                ],
                1_000_000,
                64_000,
                Native,
                true,
                Pricing::new(1.0, 5.0),
                false,
            ),
            true,
        ),
        g(
            m(
                "fable-5-1m",
                "Fable 5 (1M)",
                "anthropic.claude-fable-5",
                &["fable", "fable-5", "claude-fable-5"],
                1_000_000,
                128_000,
                Native,
                true,
                Pricing::new(10.0, 50.0),
                false,
            ),
            true,
        ),
        g(
            m(
                "fable-5.1-1m",
                "Fable 5.1 (1M)",
                "anthropic.claude-fable-5-1",
                &[
                    "fable-5.1",
                    "claude-fable-5.1",
                    "claude-fable-5-1",
                    "claude-fable-5-1[1m]",
                ],
                1_000_000,
                128_000,
                Native,
                true,
                Pricing::new(10.0, 50.0),
                false,
            ),
            true,
        ),
    ]
}

/// Inference-profile prefixes Bedrock uses in model ids.
const PROFILE_PREFIXES: &[&str] = &["us-gov", "global", "apac", "us", "eu", "jp", "au", "ca"];

/// Split `us.anthropic.x` into (`us`, `anthropic.x`); `(None, id)` when there is no prefix.
pub fn split_profile(id: &str) -> (Option<&str>, &str) {
    if let Some((p, rest)) = id.split_once('.') {
        if PROFILE_PREFIXES.contains(&p) {
            return (Some(p), rest);
        }
    }
    (None, id)
}

/// Inference-profile prefix for an AWS region.
pub fn profile_prefix(region: &str) -> &'static str {
    if region.starts_with("us-gov") {
        "us-gov"
    } else if region.starts_with("us-") || region.starts_with("ca-") || region.starts_with("sa-") {
        "us"
    } else if region.starts_with("eu-") {
        "eu"
    } else if region == "ap-northeast-1" || region == "ap-northeast-3" {
        // Japan profile.
        "jp"
    } else if region.starts_with("ap-southeast-2") || region == "ap-southeast-4" {
        "au"
    } else if region.starts_with("ap-") || region.starts_with("me-") {
        "apac"
    } else {
        "us"
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// The id to send to Bedrock.
    pub id: String,
    pub info: Option<ModelInfo>,
    /// True when `id` differs from what was asked for (alias expansion).
    pub expanded: bool,
}

pub struct Registry {
    rows: Vec<ModelInfo>,
}

impl Default for Registry {
    fn default() -> Self {
        Registry { rows: builtin() }
    }
}

impl Registry {
    pub fn rows(&self) -> &[ModelInfo] {
        &self.rows
    }

    /// Builtins plus the optional `$DEV_TEAM_HOME/models.json` overlay (bad overlay is ignored).
    pub fn load() -> Self {
        let mut r = Registry::default();
        r.merge_overlay(&crate::paths::home().join("models.json"));
        r
    }

    /// Add/replace rows (matched by key) from a JSON array file. Returns rows applied.
    pub fn merge_overlay(&mut self, path: &Path) -> usize {
        let Ok(s) = std::fs::read_to_string(path) else {
            return 0;
        };
        let Ok(extra) = serde_json::from_str::<Vec<ModelInfo>>(&s) else {
            return 0;
        };
        let n = extra.len();
        for e in extra {
            match self.rows.iter_mut().find(|r| r.key == e.key) {
                Some(slot) => *slot = e,
                None => self.rows.push(e),
            }
        }
        n
    }

    pub fn default_model(&self) -> &ModelInfo {
        self.rows
            .iter()
            .find(|r| r.default)
            .unwrap_or(&self.rows[0])
    }

    fn find_alias(&self, n: &str) -> Option<&ModelInfo> {
        let n = n.trim().to_ascii_lowercase();
        if n.is_empty() {
            return None;
        }
        self.rows.iter().find(|r| {
            r.key.to_ascii_lowercase() == n || r.aliases.iter().any(|a| a.to_ascii_lowercase() == n)
        })
    }

    fn find_base(&self, id: &str) -> Option<&ModelInfo> {
        let n = id.trim().to_ascii_lowercase();
        let (_, bare) = split_profile(&n);
        self.rows
            .iter()
            .find(|r| r.base_id.to_ascii_lowercase() == bare)
    }

    /// Row by alias, canonical key or base id (profile prefix ignored). Case-insensitive.
    pub fn find(&self, name: &str) -> Option<&ModelInfo> {
        self.find_alias(name).or_else(|| self.find_base(name))
    }

    pub fn resolve(&self, name: &str, region: &str) -> Resolved {
        let name = name.trim();
        if name.starts_with("arn:") {
            // ARNs carry the id at the end; look up capabilities but never rewrite.
            let tail = name.rsplit('/').next().unwrap_or(name);
            return Resolved {
                id: name.to_string(),
                info: self.find(tail).cloned(),
                expanded: false,
            };
        }
        if let Some(info) = self.find_alias(name) {
            return Resolved {
                id: format!(
                    "{}.{}",
                    if info.global_profile {
                        "global"
                    } else {
                        profile_prefix(region)
                    },
                    info.base_id
                ),
                info: Some(info.clone()),
                expanded: true,
            };
        }
        Resolved {
            id: name.to_string(),
            info: self.find_base(name).cloned(),
            expanded: false,
        }
    }
}

/// Convenience over the default registry (builtins only).
pub fn resolve(name: &str, region: &str) -> Resolved {
    Registry::default().resolve(name, region)
}

/// Context window for any model id/alias; falls back to 200k for unknown models.
pub fn context_window(name: &str) -> u64 {
    Registry::default()
        .find(name)
        .map(|i| i.window)
        .unwrap_or(200_000)
}

/// Cost for a usage tuple, `None` when the model is unpriced.
pub fn cost_usd(
    name: &str,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
) -> Option<f64> {
    Registry::default()
        .find(name)
        .map(|i| i.pricing.cost(input, output, cache_read, cache_write))
}

/// Render the `dev-team models` table (or one resolution when `name` is given).
pub fn render(
    reg: &Registry,
    region: &str,
    configured: Option<&str>,
    name: Option<&str>,
    json: bool,
) -> Result<String, String> {
    if let Some(n) = name {
        let r = reg.resolve(n, region);
        if json {
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "id": r.id, "expanded": r.expanded, "info": r.info,
            }))
            .unwrap_or_default());
        }
        let mut out = format!(
            "{}{}\n",
            r.id,
            if r.expanded { "  (from alias)" } else { "" }
        );
        match r.info {
            Some(i) => out.push_str(&format!(
                "{} | window {}k | max output {}k | effort {:?} | cache {} | ${}/${} per Mtok in/out\n",
                i.display,
                i.window / 1000,
                i.max_output / 1000,
                i.effort,
                if i.caching { "yes" } else { "no" },
                i.pricing.input,
                i.pricing.output
            )),
            None => out.push_str("not in the registry (capabilities unknown: no effort, no caching)\n"),
        }
        return Ok(out);
    }
    if json {
        let rows: Vec<_> = reg
            .rows()
            .iter()
            .map(|i| {
                serde_json::json!({"info": i, "id": format!("{}.{}", profile_prefix(region), i.base_id)})
            })
            .collect();
        return Ok(serde_json::to_string_pretty(&rows).unwrap_or_default());
    }
    let active = configured
        .map(|c| reg.resolve(c, region).id)
        .unwrap_or_else(|| reg.resolve(&reg.default_model().key, region).id);
    let mut out = format!(
        "Region {region} (profile prefix {})\n",
        profile_prefix(region)
    );
    for i in reg.rows() {
        let id = format!("{}.{}", profile_prefix(region), i.base_id);
        out.push_str(&format!(
            "{} {:<12} {:<20} {:>5}k  effort:{:<8} cache:{:<3} ${:>5}/{:<6}  {}\n",
            if id == active { "*" } else { " " },
            i.key,
            i.aliases.first().map(String::as_str).unwrap_or("-"),
            i.window / 1000,
            format!("{:?}", i.effort).to_lowercase(),
            if i.caching { "yes" } else { "no" },
            i.pricing.input,
            i.pricing.output,
            id
        ));
    }
    out.push_str("\n* active. Prices are USD per million tokens (input/output).\n");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn short_5_5_aliases_and_real_opus_4_6_id_resolve() {
        for (alias, id) in [
            ("haiku-5.5", "us-east-1.x"),
            ("sonnet-5.5", ""),
            ("opus-5.5", ""),
            ("haiku-5-5", ""),
        ] {
            let _ = id;
            let r = resolve(alias, "us-east-1");
            assert!(r.expanded && r.info.is_some(), "{alias} -> {}", r.id);
            assert!(r.id.starts_with("global.anthropic.claude-"), "{}", r.id);
        }
        assert_eq!(
            resolve("opus-4.6", "us-east-1").id,
            "global.anthropic.claude-opus-4-6-v1"
        );
        // The real Bedrock id (with a regional prefix) is a known model with caching and effort.
        let r = resolve("us.anthropic.claude-opus-4-6-v1", "us-east-1");
        let i = r.info.expect("registry knows the real opus 4.6 id");
        assert!(i.caching && i.supports_effort());
    }

    #[test]
    fn effort_parse() {
        assert_eq!(Effort::parse("High").unwrap(), Some(Effort::High));
        assert_eq!(Effort::parse("off").unwrap(), None);
        assert_eq!(Effort::parse("xhigh").unwrap(), Some(Effort::Max));
        assert!(Effort::parse("wild").is_err());
        assert!(Effort::Low.thinking_budget() < Effort::Max.thinking_budget());
        assert_eq!(Effort::Max.native_level(), "high");
    }

    #[test]
    fn alias_expands_to_regional_profile() {
        let r = resolve("sonnet", "us-east-1");
        assert_eq!(r.id, "us.anthropic.claude-sonnet-4-5-20250929-v1:0");
        assert!(r.expanded);
        assert_eq!(
            resolve("Opus", "eu-west-1").id,
            "eu.anthropic.claude-opus-4-5-20251101-v1:0"
        );
        assert_eq!(
            resolve("haiku-4.5", "ap-southeast-1").id,
            "apac.anthropic.claude-haiku-4-5-20251001-v1:0"
        );
        assert_eq!(profile_prefix("ap-northeast-1"), "jp");
        assert_eq!(profile_prefix("ap-southeast-2"), "au");
        assert_eq!(profile_prefix("us-gov-west-1"), "us-gov");
    }

    #[test]
    fn full_ids_and_unknowns_pass_through() {
        let id = "global.anthropic.claude-opus-4-5-20251101-v1:0";
        let r = resolve(id, "us-east-1");
        assert_eq!(r.id, id);
        assert!(!r.expanded);
        assert_eq!(r.info.unwrap().key, "opus-4.5");
        // Bare base id keeps its spelling (no silent profile rewrite).
        let b = resolve("anthropic.claude-sonnet-4-20250514-v1:0", "us-east-1");
        assert_eq!(b.id, "anthropic.claude-sonnet-4-20250514-v1:0");
        assert_eq!(b.info.unwrap().key, "sonnet-4");
        let u = resolve("us.anthropic.m-v1:0", "us-east-1");
        assert_eq!(u.id, "us.anthropic.m-v1:0");
        assert!(u.info.is_none());
        let arn = "arn:aws:bedrock:us-east-1:123:application-inference-profile/abc";
        assert_eq!(resolve(arn, "us-east-1").id, arn);
        assert_eq!(resolve("m", "us-east-1").id, "m");
    }

    #[test]
    fn windows_pricing_and_cost() {
        assert_eq!(context_window("opus"), 200_000);
        assert_eq!(context_window("who-knows"), 200_000);
        let c = cost_usd("sonnet", 1_000_000, 1_000_000, 1_000_000, 1_000_000).unwrap();
        assert!((c - (3.0 + 15.0 + 0.3 + 3.75)).abs() < 1e-9);
        assert!(cost_usd("nope", 1, 1, 0, 0).is_none());
    }

    #[test]
    fn registry_invariants() {
        let r = Registry::default();
        assert_eq!(r.rows().iter().filter(|x| x.default).count(), 1);
        assert_eq!(r.default_model().key, "sonnet-5.5-1m");
        let mut seen = std::collections::HashSet::new();
        for row in r.rows() {
            assert!(seen.insert(row.key.clone()), "dup key {}", row.key);
            for a in &row.aliases {
                assert!(seen.insert(a.clone()), "dup alias {a}");
            }
        }
        assert!(!r.find("haiku-3.5").unwrap().supports_effort());
        assert!(r.find("opus").unwrap().supports_effort());
    }

    #[test]
    fn newer_rows_use_global_profile_and_1m_beta() {
        let r = Registry::default();
        let x = r.resolve("opus-4.8-1m", "eu-west-1");
        assert_eq!(x.id, "global.anthropic.claude-opus-4-8");
        let i = x.info.unwrap();
        assert!(i.window_1m && i.window == 1_000_000);
        assert!(!r.resolve("opus-4.8", "us-east-1").info.unwrap().window_1m);
        assert_eq!(
            r.resolve("fable", "us-east-1").info.unwrap().key,
            "fable-5-1m"
        );
        // bare aliases still point at the original defaults
        assert_eq!(
            r.resolve("sonnet", "us-east-1").info.unwrap().key,
            "sonnet-4.5"
        );
    }

    #[test]
    fn overlay_adds_and_replaces() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("models.json");
        let mut custom = builtin()[0].clone();
        custom.window = 1_000_000;
        let mut extra = custom.clone();
        extra.key = "mine".into();
        extra.aliases = vec!["m1".into()];
        extra.default = false;
        std::fs::write(&p, serde_json::to_string(&vec![custom, extra]).unwrap()).unwrap();
        let mut r = Registry::default();
        assert_eq!(r.merge_overlay(&p), 2);
        assert_eq!(r.find("sonnet").unwrap().window, 1_000_000);
        assert_eq!(r.find("m1").unwrap().key, "mine");
        std::fs::write(&p, "garbage").unwrap();
        assert_eq!(r.merge_overlay(&p), 0);
        assert_eq!(r.merge_overlay(&d.path().join("missing")), 0);
    }

    #[test]
    fn render_table_and_resolution() {
        let r = Registry::default();
        let t = render(&r, "us-east-1", None, None, false).unwrap();
        assert!(t.contains("* sonnet-5.5-1m") && t.contains("us.anthropic.claude-opus-4-5"));
        let one = render(&r, "eu-west-1", None, Some("haiku"), false).unwrap();
        assert!(one.starts_with("eu.anthropic.claude-haiku-4-5"));
        assert!(one.contains("from alias"));
        let unk = render(&r, "us-east-1", None, Some("zzz"), false).unwrap();
        assert!(unk.contains("not in the registry"));
        let j = render(&r, "us-east-1", Some("opus"), None, true).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<Value>>(&j).unwrap().len(),
            r.rows().len()
        );
        let t2 = render(&r, "us-east-1", Some("opus"), None, false).unwrap();
        assert!(t2.contains("* opus-4.5"));
    }
}
