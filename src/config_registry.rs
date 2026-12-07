//! Table-driven registry for config keys that are not fields of the typed `Config` struct:
//! sections modules read straight from `config.toml` (browser, knowledge, decisions, ...),
//! open-key maps, KiroCrew alias keys, and per-key numeric bounds. `config_layers` consults it
//! for `list/get/set/unset`, env overrides, unknown-key warnings, validation and clamping.
use serde_json::{json, Value as Json};
use toml::{Table, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Str,
    Int,
    Float,
    Bool,
    List,
    /// Free-form object (its sub-keys are open).
    Open,
}

pub struct Extra {
    pub key: &'static str,
    pub kind: Kind,
    /// JSON text of the default (`null` = unset).
    pub default: &'static str,
}

const fn e(key: &'static str, kind: Kind, default: &'static str) -> Extra {
    Extra { key, kind, default }
}

use Kind::*;

/// Keys modules read directly from `config.toml`, with type and default.
pub const EXTRAS: &[Extra] = &[
    // top level scalars
    e("timezone", Str, "null"),
    e("kiro_compat", Bool, "false"),
    e("pass_env", List, "[]"),
    e("sandbox", Str, "null"),
    // [crew] / [crews.*]
    e("crew.default_agent", Str, "null"),
    e("crew.conductor_agent", Str, "null"),
    e("crews", Open, "{}"),
    e("channels", Open, "{}"),
    // [browser]
    e("browser.enabled", Bool, "null"),
    e("browser.cdp_url", Str, "null"),
    e("browser.chrome", Str, "null"),
    e("browser.headless", Bool, "true"),
    e("browser.local_origins", List, "[]"),
    e("browser.refuse_ports", List, "[]"),
    e("browser.max_tabs", Int, "8"),
    e("browser.max_ops", Int, "200"),
    e("browser.resolve_dns", Bool, "true"),
    e("browser.isolation", Str, "\"shared\""),
    e("browser.report_changes", Bool, "false"),
    e("browser.choice", Str, "\"own\""),
    e("browser.credentials.enabled", Bool, "false"),
    e("browser.credentials.domains", List, "[]"),
    e("browser.credentials.file", Str, "null"),
    // [knowledge]
    e("knowledge.embedder", Str, "\"local\""),
    e(
        "knowledge.embed_model",
        Str,
        "\"amazon.titan-embed-text-v2:0\"",
    ),
    e("knowledge.embed_region", Str, "null"),
    e("knowledge.embed_dimensions", Int, "null"),
    e("knowledge.doc_ingest_hosts", List, "[]"),
    e("knowledge.auto_ingest_artifacts", Bool, "false"),
    e(
        "knowledge.auto_ingest_artifact_kinds",
        List,
        "[\"markdown\",\"text\",\"html\",\"json\"]",
    ),
    e("knowledge.auto_add_documents", Bool, "false"),
    e("knowledge.max_files", Int, "5000"),
    e("knowledge.extraction_model", Str, "null"),
    e("knowledge.extraction_effort", Str, "\"high\""),
    e("knowledge.extraction_pool_size", Int, "3"),
    e("knowledge.sync_interval_secs", Int, "300"),
    e("knowledge.dedup_every_n_sweeps", Int, "12"),
    // [decisions]
    e("decisions.points", List, "[]"),
    e("decisions.sample_rate", Float, "1.0"),
    e("decisions.bucket", Float, "null"),
    e("decisions.history_budget_chars", Int, "null"),
    e("decisions.timeout_ms", Int, "5000"),
    e("decisions.model", Str, "null"),
    e("decisions.model_route", Open, "{}"),
    // [skills] / [telemetry] / [summary] / [sel] / [web_search]
    e("skills.auto_create_from_sessions", Bool, "false"),
    e("skills.approval_required", Bool, "true"),
    e("skills.auto_min_tool_calls", Int, "5"),
    e("skills.auto_min_sessions", Int, "3"),
    e("skills.auto_similarity_threshold", Float, "0.85"),
    e("skills.max_auto_skills", Int, "100"),
    e("skills.stale_after_days", Int, "30"),
    e("skills.archive_after_days", Int, "90"),
    e("skills.pending_ttl_days", Int, "30"),
    e("skills.max_triggered", Int, "null"),
    e("telemetry.enabled", Bool, "true"),
    e("telemetry.retention_days", Int, "30"),
    e("telemetry.max_total_mb", Int, "100"),
    e("summary.min_user_turns", Int, "2"),
    e("summary.regenerate_after_turns", Int, "1"),
    e("summary.max_intents", Int, "50"),
    e("summary.max_constraints", Int, "50"),
    e("summary.assistant_excerpt_chars", Int, "400"),
    e("sel.keep", Int, "7"),
    e("web_search.provider", Str, "null"),
    e("web_search.endpoint", Str, "null"),
    e("web_search.api_key", Str, "null"),
    e("web_search.api_key_env", Str, "null"),
    // [hooks]
    e("hooks.auto_approve_tools", List, "[]"),
    e("hooks.auto_deny_tools", List, "[]"),
    e("hooks.confirm_tools", List, "[]"),
    e("hooks.auto_replies", Open, "{}"),
    e("hooks.transforms", Open, "{}"),
    e("hooks.context_rules", Open, "{}"),
    // sections whose readers take free-form tables
    e("gateway", Open, "{}"),
    e("monitoring", Open, "{}"),
    e("messaging", Open, "{}"),
    e("governance", Open, "{}"),
    e("metrics", Open, "{}"),
    // named memory stores and OAuth clients
    e("memory.stores", Open, "{}"),
    e("connections.oauth_clients", Open, "{}"),
    // KiroCrew [agent] / [session] keys with no typed Rust field
    e("agent.optimizer_instructions", Str, "null"),
    e("agent.soft_stop_budget_secs", Int, "null"),
    e("agent.max_channels", Int, "null"),
    e("agent.tool_search", Bool, "false"),
    e("agent.tool_search_threshold", Int, "null"),
    e("agent.tool_search_max_results", Int, "null"),
    e("agent.adaptive_concurrency", Bool, "true"),
    e("agent.adaptive_min", Int, "null"),
    e("agent.adaptive_max", Int, "null"),
    e("session.claude_prompt_cache_ttl", Str, "null"),
];

/// Maps whose sub-keys are free-form. `strings` = every value is a string.
pub struct OpenSpec {
    pub prefix: &'static str,
    pub strings: bool,
}

pub const OPEN: &[OpenSpec] = &[
    OpenSpec {
        prefix: "mcp_servers",
        strings: false,
    },
    OpenSpec {
        prefix: "agent.role_models",
        strings: true,
    },
    OpenSpec {
        prefix: "agent.role_efforts",
        strings: true,
    },
    OpenSpec {
        prefix: "crews",
        strings: false,
    },
    OpenSpec {
        prefix: "channels",
        strings: false,
    },
    OpenSpec {
        prefix: "gateway",
        strings: false,
    },
    OpenSpec {
        prefix: "monitoring",
        strings: false,
    },
    OpenSpec {
        prefix: "messaging",
        strings: false,
    },
    OpenSpec {
        prefix: "governance",
        strings: false,
    },
    OpenSpec {
        prefix: "metrics",
        strings: false,
    },
    OpenSpec {
        prefix: "memory.stores",
        strings: false,
    },
    OpenSpec {
        prefix: "connections.oauth_clients",
        strings: false,
    },
    OpenSpec {
        prefix: "decisions.model_route",
        strings: true,
    },
    OpenSpec {
        prefix: "hooks.auto_replies",
        strings: true,
    },
    OpenSpec {
        prefix: "hooks.transforms",
        strings: true,
    },
    OpenSpec {
        prefix: "hooks.context_rules",
        strings: true,
    },
];

/// The open spec covering `key` as a sub-key (`key` strictly below the prefix).
pub fn open_spec(key: &str) -> Option<&'static OpenSpec> {
    OPEN.iter().find(|o| {
        key.len() > o.prefix.len()
            && key.starts_with(o.prefix)
            && key.as_bytes()[o.prefix.len()] == b'.'
    })
}

/// `key` is itself an open map root (`agent.role_models`).
pub fn is_open_root(key: &str) -> bool {
    OPEN.iter().any(|o| o.prefix == key)
}

pub fn is_open(key: &str) -> bool {
    open_spec(key).is_some()
}

pub fn extra(key: &str) -> Option<&'static Extra> {
    EXTRAS.iter().find(|x| x.key == key)
}

fn put(root: &mut Json, key: &str, v: Json) {
    let segs: Vec<&str> = key.split('.').collect();
    let mut cur = root;
    for s in &segs[..segs.len() - 1] {
        if !cur.get(*s).is_some_and(|c| c.is_object()) {
            cur[*s] = json!({});
        }
        cur = cur.get_mut(*s).unwrap();
    }
    cur[segs[segs.len() - 1]] = v;
}

/// Default tree of every registered extra key.
pub fn extras_schema() -> Json {
    let mut root = json!({});
    for x in EXTRAS {
        put(
            &mut root,
            x.key,
            serde_json::from_str(x.default).unwrap_or(Json::Null),
        );
    }
    root
}

/// Does JSON `v` fit `kind`? (null always fits: it means unset.)
pub fn json_fits(kind: Kind, v: &Json) -> bool {
    match kind {
        Str => v.is_string() || v.is_null(),
        Int => v.is_i64() || v.is_u64() || v.is_null(),
        Float => v.is_number() || v.is_null(),
        Bool => v.is_boolean() || v.is_null(),
        List => v.is_array() || v.is_null(),
        Open => v.is_object(),
    }
}

// ---- aliases ---------------------------------------------------------------------------

/// KiroCrew key -> canonical dev-team key.
pub const ALIASES: &[(&str, &str)] = &[
    ("agent.fallback_model", "fallback_models"),
    ("agent.refusal_fallback_model", "refusal_fallback_model"),
    ("agent.chat_turn_timeout_secs", "idle_timeout_secs"),
    ("agent.model", "model"),
    ("agent.reasoning_effort", "effort"),
    (
        "agent.mcp_quarantine_after_failures",
        "mcp_quarantine_after",
    ),
];

pub fn canonical(key: &str) -> &str {
    ALIASES
        .iter()
        .find(|(a, _)| *a == key)
        .map(|(_, c)| *c)
        .unwrap_or(key)
}

pub fn is_alias(key: &str) -> bool {
    ALIASES.iter().any(|(a, _)| *a == key)
}

/// `agent.fallback_model` coercion: trim; empty (or `auto`, which has no chain here) = off.
pub fn coerce_fallback_model(raw: &str) -> Vec<String> {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("auto") || t.contains(char::is_whitespace) {
        vec![]
    } else {
        vec![t.to_string()]
    }
}

/// Move alias keys of one layer onto their canonical keys (an explicit canonical key wins).
pub fn normalize_aliases(t: &mut Table) {
    for (alias, canon) in ALIASES {
        let segs: Vec<&str> = alias.split('.').collect();
        let Some(Value::Table(sec)) = t.get_mut(segs[0]) else {
            continue;
        };
        let Some(v) = sec.remove(segs[1]) else {
            continue;
        };
        let v = if *alias == "agent.fallback_model" {
            match &v {
                Value::String(s) => Value::Array(
                    coerce_fallback_model(s)
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                ),
                Value::Array(_) => v,
                _ => Value::Array(vec![]),
            }
        } else {
            v
        };
        if !t.contains_key(*canon) {
            t.insert((*canon).to_string(), v);
        }
    }
}

// ---- numeric bounds --------------------------------------------------------------------

pub struct Bound {
    pub key: &'static str,
    pub min: f64,
    pub max: f64,
    /// 0 is a valid sentinel (off/auto) outside the range.
    pub zero_ok: bool,
}

const fn b(key: &'static str, min: f64, max: f64, zero_ok: bool) -> Bound {
    Bound {
        key,
        min,
        max,
        zero_ok,
    }
}

const BIG: f64 = 1e12;

pub const BOUNDS: &[Bound] = &[
    b("max_iterations", 1.0, 1000.0, false),
    b("compaction_threshold", 1000.0, BIG, false),
    b("mcp_quarantine_after", 0.0, 100.0, false),
    b("mcp_probe_timeout_secs", 5.0, 120.0, false),
    b("idle_timeout_secs", 5.0, 86400.0, true),
    b("agent.subagent_timeout_secs", 60.0, 86400.0, true),
    b("agent.max_subagents", 0.0, 256.0, false),
    b("agent.subagent_auto_max", 1.0, 256.0, false),
    b("agent.spawn_min_memory_gb", 0.0, 1024.0, false),
    b("agent.subagent_result_ttl_secs", 0.0, 604800.0, false),
    b("agent.completion_keep_chars", 0.0, 100000.0, false),
    b("agent.workflow_run_timeout_secs", 60.0, 21600.0, false),
    b("agent.subagent_max_turns", 1.0, 1000.0, false),
    b("agent.soft_stop_budget_secs", 0.0, 86400.0, false),
    b("agent.subagent_queue_max_wait_secs", 0.0, 86400.0, false),
    b("agent.subagent_stall_idle_secs", 0.0, 86400.0, false),
    b("agent.subagent_spawn_stagger_secs", 0.0, 60.0, false),
    b("agent.max_channels", 1.0, 1000.0, false),
    b("agent.tool_search_threshold", 0.0, 1000.0, false),
    b("agent.tool_search_max_results", 1.0, 50.0, false),
    b("session.empty_response_max_continues", 1.0, 10.0, false),
    b("heartbeat.interval", 10.0, 86400.0, true),
    b("heartbeat.task_timeout_secs", 10.0, 86400.0, false),
    b("taskrunner.max_parallel_steps", 1.0, 32.0, false),
    b("memory.embedding_dim", 16.0, 4096.0, false),
    b("memory.semantic_min_score", 0.0, 1.0, false),
    b("memory.essential_chars", 0.0, 100000.0, false),
    b("memory.history_max_days", 0.0, 36500.0, false),
    b("memory.history_idle_hours", 0.5, 24.0, false),
    b("memory.backup_keep", 1.0, 100.0, false),
    b("memory.consolidation_threshold", 0.0, 10000.0, false),
    b("browser.max_tabs", 1.0, 64.0, false),
    b("browser.max_ops", 1.0, 100000.0, false),
    b("knowledge.max_files", 1.0, 1_000_000.0, false),
    b("knowledge.extraction_pool_size", 1.0, 32.0, false),
    b("knowledge.sync_interval_secs", 10.0, 86400.0, false),
    b("decisions.sample_rate", 0.0, 1.0, false),
    b("decisions.bucket", 0.0, 100.0, false),
    b("decisions.timeout_ms", 100.0, 120000.0, false),
    b("sel.keep", 7.0, 64.0, false),
    b("summary.max_intents", 1.0, 500.0, false),
    b("summary.max_constraints", 0.0, 500.0, false),
    b("summary.assistant_excerpt_chars", 40.0, 4000.0, false),
    b("telemetry.retention_days", 1.0, 3650.0, false),
];

pub fn bound(key: &str) -> Option<&'static Bound> {
    BOUNDS.iter().find(|x| x.key == key)
}

fn get_path<'a>(t: &'a Table, key: &str) -> Option<&'a Value> {
    let mut segs = key.split('.');
    let mut cur = t.get(segs.next()?)?;
    for s in segs {
        cur = cur.as_table()?.get(s)?;
    }
    Some(cur)
}

fn get_path_mut<'a>(t: &'a mut Table, key: &str) -> Option<&'a mut Value> {
    let mut segs = key.split('.');
    let mut cur = t.get_mut(segs.next()?)?;
    for s in segs {
        cur = cur.as_table_mut()?.get_mut(s)?;
    }
    Some(cur)
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Integer(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        _ => None,
    }
}

impl Bound {
    pub fn range(&self) -> String {
        let f = |x: f64| {
            if x.fract() == 0.0 {
                format!("{}", x as i64)
            } else {
                x.to_string()
            }
        };
        let zero = if self.zero_ok { " (or 0)" } else { "" };
        if self.max >= BIG {
            format!("{}.. {zero}", f(self.min)).trim().to_string()
        } else {
            format!("{}..={}{zero}", f(self.min), f(self.max))
        }
    }
    fn ok(&self, x: f64) -> bool {
        (self.zero_ok && x == 0.0) || (x >= self.min && x <= self.max)
    }
}

/// Clamp every out-of-range numeric in `t`; returns `(key, message)` per clamp.
pub fn apply_bounds(t: &mut Table) -> Vec<(String, String)> {
    let mut out = vec![];
    for bd in BOUNDS {
        let Some(v) = get_path_mut(t, bd.key) else {
            continue;
        };
        let Some(x) = num(v) else { continue };
        if bd.ok(x) {
            continue;
        }
        let c = x.clamp(bd.min, bd.max);
        let msg = if x < bd.min && bd.max >= BIG {
            format!(
                "{} {} below {}; using {}",
                bd.key,
                fmt_num(x),
                fmt_num(bd.min),
                fmt_num(c)
            )
        } else {
            format!(
                "{} {} out of range {}; using {}",
                bd.key,
                fmt_num(x),
                bd.range(),
                fmt_num(c)
            )
        };
        *v = match v {
            Value::Integer(_) => Value::Integer(c as i64),
            _ => Value::Float(c),
        };
        out.push((bd.key.to_string(), msg));
    }
    out
}

fn fmt_num(x: f64) -> String {
    if x.fract() == 0.0 {
        format!("{}", x as i64)
    } else {
        x.to_string()
    }
}

/// Refuse out-of-range numerics in `t` (used by `config set`).
pub fn check_bounds(t: &Table) -> anyhow::Result<()> {
    for bd in BOUNDS {
        if let Some(x) = get_path(t, bd.key).and_then(num) {
            if !bd.ok(x) {
                anyhow::bail!(
                    "`{}` = {} is out of range; allowed {}",
                    bd.key,
                    fmt_num(x),
                    bd.range()
                );
            }
        }
    }
    Ok(())
}

/// Refuse a registered key holding a value of the wrong type.
pub fn check_extras(t: &Table) -> anyhow::Result<()> {
    for x in EXTRAS {
        let Some(v) = get_path(t, x.key) else {
            continue;
        };
        let j = serde_json::to_value(v).unwrap_or(Json::Null);
        if !json_fits(x.kind, &j) {
            anyhow::bail!("`{}` has the wrong type (expected {:?})", x.key, x.kind);
        }
    }
    Ok(())
}

/// Shortest round-trip rendering for floats that came from an `f32` field.
pub fn tidy_floats(v: &mut Json) {
    match v {
        Json::Number(n) if n.is_f64() => {
            let x = n.as_f64().unwrap_or(0.0);
            let s = (x as f32).to_string().parse::<f64>().unwrap_or(x);
            if (s as f32) as f64 == x {
                if let Some(nn) = serde_json::Number::from_f64(s) {
                    *n = nn;
                }
            }
        }
        Json::Array(a) => a.iter_mut().for_each(tidy_floats),
        Json::Object(m) => m.values_mut().for_each(tidy_floats),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_has_sections_and_open_maps() {
        let s = extras_schema();
        assert_eq!(s["browser"]["headless"], json!(true));
        assert_eq!(s["decisions"]["timeout_ms"], json!(5000));
        assert!(s["crews"].is_object());
        assert!(is_open("crews.a.agent") && is_open("agent.role_models.x"));
        assert!(!is_open("browser.nope") && is_open_root("memory.stores"));
    }

    #[test]
    fn bounds_clamp_and_refuse() {
        let mut t: Table = "[agent]\nsubagent_max_turns=99999\nsubagent_timeout_secs=5\n[memory]\nembedding_dim=9\n[heartbeat]\ninterval=0\n"
            .parse()
            .unwrap();
        assert!(check_bounds(&t).is_err());
        let c = apply_bounds(&mut t);
        assert_eq!(c.len(), 3, "{c:?}");
        assert_eq!(t["agent"]["subagent_max_turns"].as_integer(), Some(1000));
        assert_eq!(t["agent"]["subagent_timeout_secs"].as_integer(), Some(60));
        assert_eq!(t["heartbeat"]["interval"].as_integer(), Some(0));
        assert!(check_bounds(&t).is_ok());
    }

    #[test]
    fn aliases_normalize_and_floats_tidy() {
        let mut t: Table =
            "[agent]\nfallback_model=\"m1\"\nchat_turn_timeout_secs=30\nmodel=\"x\"\n"
                .parse()
                .unwrap();
        normalize_aliases(&mut t);
        assert_eq!(t["fallback_models"].as_array().unwrap().len(), 1);
        assert_eq!(t["idle_timeout_secs"].as_integer(), Some(30));
        assert_eq!(t["model"].as_str(), Some("x"));
        assert!(coerce_fallback_model("  ").is_empty() && coerce_fallback_model("auto").is_empty());
        let mut j = json!({"a": 0.2f32 as f64, "b": 0.85});
        tidy_floats(&mut j);
        assert_eq!(j["a"].to_string(), "0.2");
        assert_eq!(j["b"].to_string(), "0.85");
    }
}
