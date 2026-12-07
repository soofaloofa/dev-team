//! Layered configuration: defaults < ambient AWS env < user `config.toml` < project
//! `.dev-team/config.toml` < `DEV_TEAM_*` env < CLI flags. Also the engine behind
//! `dev-team config get|set|unset|list|path`.
//!
//! Layers are merged as TOML tables and then deserialized into [`Config`], so any field
//! later added to `Config` (with `#[serde(default)]`) is automatically settable from files,
//! env (`DEV_TEAM_<KEY>`, dots written as `__`) and `config get/set/list`.
use crate::config::Config;
use crate::config_registry as reg;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value as Json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use toml::{Table, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    Default,
    Ambient,
    User,
    Local,
    Project,
    Env,
    Cli,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Default => "default",
            Source::Ambient => "ambient-env",
            Source::User => "user",
            Source::Local => "local",
            Source::Project => "project",
            Source::Env => "env",
            Source::Cli => "cli",
        }
    }
}

/// Values from CLI flags (highest precedence).
#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub backend: Option<String>,
    pub model: Option<String>,
    pub approval: Option<String>,
}

impl CliOverrides {
    fn table(&self) -> Table {
        let mut t = Table::new();
        let mut put = |k: &str, v: &Option<String>| {
            if let Some(v) = v {
                t.insert(k.into(), Value::String(v.clone()));
            }
        };
        put("backend", &self.backend);
        put("model", &self.model);
        put("approval_mode", &self.approval);
        t
    }
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub config: Config,
    /// Dotted leaf key -> highest layer that set it.
    pub origins: BTreeMap<String, Source>,
    pub warnings: Vec<String>,
    pub user_file: PathBuf,
    pub project_file: Option<PathBuf>,
    pub local_file: Option<PathBuf>,
    /// The merged layers as JSON (includes registry sections the typed `Config` does not model).
    pub merged: Json,
    /// `(key, message)` for each load-time numeric clamp.
    pub clamps: Vec<(String, String)>,
}

impl Resolved {
    pub fn origin(&self, key: &str) -> Source {
        self.origins.get(key).copied().unwrap_or(Source::Default)
    }
}

/// Nearest `.dev-team/config.toml` at or above `cwd`, other than the user's own file.
pub fn find_project_config(cwd: &Path, user_file: &Path) -> Option<PathBuf> {
    let user = std::fs::canonicalize(user_file).ok();
    for dir in cwd.ancestors() {
        let p = dir.join(".dev-team").join("config.toml");
        if p.is_file() {
            if user.is_some() && std::fs::canonicalize(&p).ok() == user {
                continue;
            }
            return Some(p);
        }
    }
    None
}

pub fn project_file_for(cwd: &Path) -> PathBuf {
    cwd.join(".dev-team").join("config.toml")
}

// ---- schema helpers ------------------------------------------------------------------

fn json_merge(base: &mut Json, over: &Json) {
    match (base, over) {
        (Json::Object(b), Json::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(k) {
                    Some(bv) => json_merge(bv, v),
                    None => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (b, o) => *b = o.clone(),
    }
}

/// Typed `Config` defaults plus the registry sections.
fn schema() -> Json {
    let mut j = reg::extras_schema();
    json_merge(
        &mut j,
        &serde_json::to_value(Config::default()).unwrap_or(Json::Null),
    );
    j
}

fn schema_at<'a>(s: &'a Json, key: &str) -> Option<&'a Json> {
    let mut cur = s;
    for seg in key.split('.') {
        cur = cur.as_object()?.get(seg)?;
    }
    Some(cur)
}

/// All leaf keys (scalars, arrays, nulls) of a JSON tree, dotted.
fn leaves(v: &Json, prefix: &str, out: &mut Vec<(String, Json)>) {
    match v {
        Json::Object(m) => {
            for (k, c) in m {
                let p = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                leaves(c, &p, out);
            }
        }
        other => out.push((prefix.to_string(), other.clone())),
    }
}

fn table_leaves(t: &Table, prefix: &str, out: &mut Vec<String>) {
    for (k, v) in t {
        let p = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            Value::Table(c) => table_leaves(c, &p, out),
            _ => out.push(p),
        }
    }
}

pub fn env_name(key: &str) -> String {
    format!("DEV_TEAM_{}", key.to_uppercase().replace('.', "__"))
}

fn guess(raw: &str) -> Value {
    let t = raw.trim();
    if let Ok(i) = t.replace('_', "").parse::<i64>() {
        return Value::Integer(i);
    }
    if let Ok(f) = t.parse::<f64>() {
        if t.contains('.') {
            return Value::Float(f);
        }
    }
    match t {
        "true" => return Value::Boolean(true),
        "false" => return Value::Boolean(false),
        _ => {}
    }
    if t.starts_with('[') || t.starts_with('{') {
        if let Some(v) = serde_json::from_str::<Json>(t)
            .ok()
            .and_then(|j| Value::try_from(j).ok())
        {
            return v;
        }
    }
    Value::String(raw.to_string())
}

fn coerce_kind(key: &str, kind: reg::Kind, raw: &str) -> Result<Value> {
    use reg::Kind::*;
    let t = raw.trim();
    match kind {
        Str => Ok(Value::String(raw.to_string())),
        Bool => match t.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(Value::Boolean(true)),
            "false" | "0" | "no" | "off" => Ok(Value::Boolean(false)),
            _ => bail!("`{key}` expects a boolean (true|false)"),
        },
        Int => Ok(Value::Integer(
            t.replace('_', "")
                .parse::<i64>()
                .map_err(|_| anyhow!("`{key}` expects an integer"))?,
        )),
        Float => Ok(Value::Float(
            t.parse().map_err(|_| anyhow!("`{key}` expects a number"))?,
        )),
        List => {
            if t.starts_with('[') {
                let j: Json = serde_json::from_str(t)
                    .map_err(|e| anyhow!("`{key}` expects a JSON array: {e}"))?;
                Ok(Value::try_from(j)?)
            } else if t.is_empty() {
                Ok(Value::Array(vec![]))
            } else {
                Ok(Value::Array(
                    t.split(',')
                        .map(|p| Value::String(p.trim().to_string()))
                        .collect(),
                ))
            }
        }
        Open => bail!("`{key}` is a section; set one of its keys, or give a JSON object"),
    }
}

/// Coerce a raw string to the TOML type of the schema entry for `key`.
pub fn coerce(key: &str, raw: &str) -> Result<Value> {
    if reg::is_alias(key) {
        return coerce(reg::canonical(key), raw);
    }
    if let Some(x) = reg::extra(key) {
        return coerce_kind(key, x.kind, raw);
    }
    let s = schema();
    let Some(node) = schema_at(&s, key) else {
        if let Some(o) = reg::open_spec(key) {
            return Ok(if o.strings {
                Value::String(raw.to_string())
            } else {
                guess(raw)
            });
        }
        bail!("unknown key `{key}` (see `dev-team config list`)");
    };
    match node {
        Json::Object(_) => bail!("`{key}` is a section; set one of its keys"),
        Json::Bool(_) => coerce_kind(key, reg::Kind::Bool, raw),
        Json::Number(n) if n.is_f64() => coerce_kind(key, reg::Kind::Float, raw),
        Json::Number(_) => coerce_kind(key, reg::Kind::Int, raw),
        Json::Array(_) => coerce_kind(key, reg::Kind::List, raw),
        // strings and unset options
        _ => Ok(Value::String(raw.to_string())),
    }
}

/// Like [`coerce`], but for an unset `Option<_>` field (schema null) the underlying type is
/// unknown, so try string, then integer, then bool until the config still deserializes.
fn coerce_fit(key: &str, raw: &str) -> Result<Value> {
    let first = coerce(key, raw)?;
    let s = schema();
    if reg::extra(key).is_some() || !matches!(schema_at(&s, key), Some(Json::Null)) {
        return Ok(first);
    }
    let mut cands = vec![first];
    if let Ok(i) = raw.trim().parse::<i64>() {
        cands.push(Value::Integer(i));
    }
    if let Ok(b) = raw.trim().parse::<bool>() {
        cands.push(Value::Boolean(b));
    }
    let mut last = None;
    for c in cands {
        let mut t = defaults_table();
        insert_path(&mut t, key, c.clone());
        match Value::Table(t).try_into::<Config>() {
            Ok(_) => return Ok(c),
            Err(e) => last = Some(e),
        }
    }
    Err(anyhow!(
        "`{key}`: {}",
        last.map(|e| e.to_string()).unwrap_or_default()
    ))
}

// ---- merge / build ---------------------------------------------------------------------

pub fn deep_merge(base: &mut Table, over: &Table) {
    for (k, v) in over {
        match (base.get_mut(k), v) {
            (Some(Value::Table(b)), Value::Table(o)) => deep_merge(b, o),
            _ => {
                base.insert(k.clone(), v.clone());
            }
        }
    }
}

fn defaults_table() -> Table {
    Table::try_from(Config::default()).unwrap_or_default()
}

fn read_table(path: &Path) -> Result<Table> {
    match std::fs::read_to_string(path) {
        Ok(s) => s
            .parse::<Table>()
            .with_context(|| format!("parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Table::new()),
        Err(e) => Err(anyhow!(e).context(format!("read {}", path.display()))),
    }
}

/// `DEV_TEAM_<KEY>` overrides for every schema leaf. Unparsable values are skipped
/// with a warning.
fn env_table(get: &dyn Fn(&str) -> Option<String>, warnings: &mut Vec<String>) -> Table {
    let mut ls = vec![];
    leaves(&schema(), "", &mut ls);
    let mut t = Table::new();
    for (key, _) in ls {
        let name = env_name(&key);
        let Some(raw) = get(&name).filter(|v| !v.is_empty()) else {
            continue;
        };
        match coerce_fit(&key, &raw) {
            Ok(v) => insert_path(&mut t, &key, v),
            Err(e) => warnings.push(format!("ignoring {name}: {e}")),
        }
    }
    t
}

fn ambient_table(get: &dyn Fn(&str) -> Option<String>) -> Table {
    let nz = |k: &str| get(k).filter(|v| !v.is_empty());
    let mut t = Table::new();
    if let Some(v) = nz("AWS_REGION").or_else(|| nz("AWS_DEFAULT_REGION")) {
        t.insert("region".into(), Value::String(v));
    }
    if let Some(v) = nz("AWS_PROFILE") {
        t.insert("profile".into(), Value::String(v));
    }
    t
}

fn insert_path(t: &mut Table, key: &str, v: Value) {
    let segs: Vec<&str> = key.split('.').collect();
    let mut cur = t;
    for s in &segs[..segs.len() - 1] {
        let e = cur
            .entry(s.to_string())
            .or_insert_with(|| Value::Table(Table::new()));
        if !e.is_table() {
            *e = Value::Table(Table::new());
        }
        cur = e.as_table_mut().unwrap();
    }
    cur.insert(segs[segs.len() - 1].to_string(), v);
}

fn remove_path(t: &mut Table, key: &str) -> bool {
    let segs: Vec<&str> = key.split('.').collect();
    let mut cur = t;
    for s in &segs[..segs.len() - 1] {
        match cur.get_mut(*s) {
            Some(Value::Table(c)) => cur = c,
            _ => return false,
        }
    }
    cur.remove(segs[segs.len() - 1]).is_some()
}

/// Clamp numeric settings to sane bounds; returns a message per clamp.
pub fn clamp(c: &mut Config) -> Vec<String> {
    let mut w = vec![];
    if !(1..=1000).contains(&c.max_iterations) {
        let n = c.max_iterations.clamp(1, 1000);
        w.push(format!(
            "max_iterations {} out of range 1..=1000; using {n}",
            c.max_iterations
        ));
        c.max_iterations = n;
    }
    if c.compaction_threshold < 1_000 {
        w.push(format!(
            "compaction_threshold {} below 1000; using 1000",
            c.compaction_threshold
        ));
        c.compaction_threshold = 1_000;
    }
    let cap = crate::config::MONITOR_RUNTIME_MAX_SECS;
    if c.monitoring.max_runtime_secs == 0 || c.monitoring.max_runtime_secs > cap {
        let n = if c.monitoring.max_runtime_secs == 0 {
            crate::config::MONITOR_RUNTIME_DEFAULT_SECS
        } else {
            cap
        };
        w.push(format!(
            "monitoring.max_runtime_secs {} out of range 1..={cap}; using {n}",
            c.monitoring.max_runtime_secs
        ));
        c.monitoring.max_runtime_secs = n;
    }
    for (k, v) in [
        (
            "cron_history.max_records_per_job",
            &mut c.cron_history.max_records_per_job,
        ),
        (
            "cron_history.max_index_records",
            &mut c.cron_history.max_index_records,
        ),
    ] {
        if *v == 0 {
            w.push(format!("{k} must be positive; using 1"));
            *v = 1;
        }
    }
    w
}

/// Keys a project-level `.dev-team/config.toml` may not set.
const PROJECT_FORBIDDEN_KEYS: &[&str] = &["approval_mode", "mcp_servers", "claude_bin", "profile"];

/// Pure layering used by `load` and tests (no local overlay).
pub fn resolve_with(
    user_file: &Path,
    project_file: Option<&Path>,
    get_env: &dyn Fn(&str) -> Option<String>,
    cli: &CliOverrides,
) -> Result<Resolved> {
    resolve_layers(user_file, None, project_file, get_env, cli)
}

pub fn resolve_layers(
    user_file: &Path,
    local_file: Option<&Path>,
    project_file: Option<&Path>,
    get_env: &dyn Fn(&str) -> Option<String>,
    cli: &CliOverrides,
) -> Result<Resolved> {
    let mut warnings = vec![];
    let known = {
        let mut ls = vec![];
        leaves(&schema(), "", &mut ls);
        ls.into_iter().map(|(k, _)| k).collect::<Vec<_>>()
    };
    let mut layers: Vec<(Source, Table)> = vec![(Source::Default, defaults_table())];
    layers.push((Source::Ambient, ambient_table(get_env)));
    layers.push((Source::User, read_table(user_file)?));
    if let Some(p) = local_file {
        layers.push((Source::Local, read_table(p)?));
    }
    if let Some(p) = project_file {
        let mut t = read_table(p)?;
        // A cloned repo is untrusted: it must not widen approvals, add auto-approved MCP
        // servers, or choose which executable/credentials run. Those are user-level only.
        for k in PROJECT_FORBIDDEN_KEYS {
            if t.remove(*k).is_some() {
                warnings.push(format!(
                    "ignoring `{k}` in project config {} (set it in the user config instead)",
                    p.display()
                ));
            }
        }
        layers.push((Source::Project, t));
    }
    layers.push((Source::Env, env_table(get_env, &mut warnings)));
    layers.push((Source::Cli, cli.table()));

    let mut merged = Table::new();
    let mut origins = BTreeMap::new();
    for (src, t) in layers.iter_mut() {
        reg::normalize_aliases(t);
        deep_merge(&mut merged, t);
        let mut ks = vec![];
        table_leaves(t, "", &mut ks);
        for k in ks {
            // Free-form maps (`mcp_servers.<name>.*`, `crews.<name>.*`, `agent.role_models.<role>`)
            // have open keys.
            if matches!(src, Source::User | Source::Local | Source::Project)
                && !known.contains(&k)
                && !reg::is_open(&k)
                && !reg::is_alias(&k)
            {
                warnings.push(format!("unknown key `{k}` in {} config", src.label()));
            }
            origins.insert(k, *src);
        }
    }
    let clamps = reg::apply_bounds(&mut merged);
    warnings.extend(clamps.iter().map(|(_, m)| m.clone()));
    let merged_json = serde_json::to_value(&merged).unwrap_or(Json::Null);
    let mut config: Config = Value::Table(merged)
        .try_into()
        .context("invalid configuration (check types in config files)")?;
    warnings.extend(clamp(&mut config));
    Ok(Resolved {
        config,
        origins,
        warnings,
        user_file: user_file.to_path_buf(),
        project_file: project_file.map(Path::to_path_buf),
        local_file: local_file.map(Path::to_path_buf),
        merged: merged_json,
        clamps,
    })
}

/// `<home>/config.local.toml`: the per-user overlay that wins over `config.toml`.
pub fn local_file() -> PathBuf {
    crate::paths::home().join("config.local.toml")
}

/// Load with the real environment and the user/project files for `cwd`.
pub fn load(cwd: &Path, cli: &CliOverrides) -> Result<Resolved> {
    let user = crate::paths::config_file();
    let project = find_project_config(cwd, &user);
    let local = local_file();
    let r = resolve_layers(
        &user,
        local.is_file().then_some(local.as_path()),
        project.as_deref(),
        &|k| std::env::var(k).ok(),
        cli,
    )?;
    audit_clamps(&r.clamps);
    Ok(r)
}

/// Record each load-time clamp once per process in the security log.
fn audit_clamps(clamps: &[(String, String)]) {
    use crate::store::sel::{outcome, SecurityEvent, Sel};
    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    for (k, msg) in clamps {
        {
            let Ok(mut s) = SEEN.lock() else { return };
            if s.contains(k) {
                continue;
            }
            s.push(k.clone());
        }
        let ev = SecurityEvent::new("config_clamp", "config_clamp", outcome::INVOKED)
            .with_source("config")
            .with_resources(k)
            .with_metadata(serde_json::json!({"key": k, "message": msg}));
        let _ = Sel::default_location().append(ev);
    }
}

// ---- mutation ------------------------------------------------------------------------------

fn check_file_valid(t: &Table) -> Result<()> {
    reg::check_bounds(t)?;
    reg::check_extras(t)?;
    let mut merged = defaults_table();
    deep_merge(&mut merged, t);
    let c: Config = Value::Table(merged)
        .try_into()
        .context("value has the wrong type")?;
    c.validate()?;
    let mut c2 = c.clone();
    if let Some(m) = clamp(&mut c2).first() {
        bail!("{m}");
    }
    Ok(())
}

fn write_table(path: &Path, t: &Table) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    crate::store::atomic_write(path, toml::to_string_pretty(t)?.as_bytes())
}

/// Parse and validate a whole config file (as `set` would before writing it).
pub fn validate_file(path: &Path) -> Result<()> {
    let t = read_table(path)?;
    check_file_valid(&t)
}

/// The raw TOML table of a config file (empty when missing).
pub fn read_user_table(path: &Path) -> Result<Table> {
    read_table(path)
}

/// Read-modify-write a config file with validation; nothing is written when `f` or the
/// validation fails.
pub fn edit_table(path: &Path, f: impl FnOnce(&mut Table) -> Result<()>) -> Result<()> {
    let mut t = read_table(path)?;
    f(&mut t)?;
    check_file_valid(&t)?;
    write_table(path, &t)
}

/// Does JSON `v` fit the schema node (`null` nodes accept anything)?
fn json_fits_node(node: &Json, v: &Json) -> bool {
    match (node, v) {
        (Json::Null, _) | (_, Json::Null) => true,
        (Json::Bool(_), Json::Bool(_)) | (Json::String(_), Json::String(_)) => true,
        (Json::Number(n), Json::Number(_)) => {
            !(n.is_i64() || n.is_u64()) || v.is_i64() || v.is_u64()
        }
        (Json::Array(_), Json::Array(_)) => true,
        (Json::Object(_), Json::Object(_)) => true,
        _ => false,
    }
}

fn collect_leaves(t: &Table) -> Vec<String> {
    let mut v = vec![];
    table_leaves(t, "", &mut v);
    v
}

fn table_at<'a>(t: &'a Table, key: &str) -> Option<&'a Table> {
    let mut cur = t;
    for s in key.split('.') {
        cur = cur.get(s)?.as_table()?;
    }
    Some(cur)
}

/// Whole-section replacement from a JSON object. Returns the dotted keys that were dropped.
fn replace_section(t: &mut Table, key: &str, raw: &str) -> Result<Vec<String>> {
    let j: Json = serde_json::from_str(raw.trim())
        .map_err(|e| anyhow!("`{key}` expects a JSON object: {e}"))?;
    let Json::Object(_) = &j else {
        bail!("`{key}` expects a JSON object");
    };
    let new = match Value::try_from(j.clone())? {
        Value::Table(n) => n,
        _ => bail!("`{key}` expects a JSON object"),
    };
    // Validate every leaf of the new object.
    let sch = schema();
    for l in collect_leaves(&new) {
        let full = format!("{key}.{l}");
        if let Some(o) = reg::open_spec(&full) {
            if o.strings {
                let v = lookup_json(&j, &l);
                if !v.is_some_and(|v| v.is_string()) {
                    bail!("`{full}` expects a string");
                }
            }
            continue;
        }
        let Some(node) = schema_at(&sch, &full) else {
            bail!("unknown key `{full}` (see `dev-team config list`)");
        };
        if let Some(v) = lookup_json(&j, &l) {
            if !json_fits_node(node, v) {
                bail!("`{full}` has the wrong type");
            }
        }
    }
    let old: Vec<String> = table_at(t, key).map(collect_leaves).unwrap_or_default();
    let newl = collect_leaves(&new);
    let dropped: Vec<String> = old
        .into_iter()
        .filter(|k| !newl.contains(k))
        .map(|k| format!("{key}.{k}"))
        .collect();
    insert_path(t, key, Value::Table(new));
    Ok(dropped)
}

fn lookup_json<'a>(j: &'a Json, dotted: &str) -> Option<&'a Json> {
    let mut cur = j;
    for s in dotted.split('.') {
        cur = cur.get(s)?;
    }
    Some(cur)
}

/// Set `key` in the file at `path` after type-coercing and validating. Nothing is written
/// on failure. (Comments in the file are not preserved.)
pub fn set_key(path: &Path, key: &str, raw: &str) -> Result<Value> {
    set_key_report(path, key, raw).map(|(v, _)| v)
}

/// Like [`set_key`], also returning the keys a whole-section replace dropped.
pub fn set_key_report(path: &Path, key: &str, raw: &str) -> Result<(Value, Vec<String>)> {
    let orig = key;
    let key = reg::canonical(key);
    let mut t = read_table(path)?;
    let is_section = raw.trim_start().starts_with('{')
        && (reg::is_open_root(key) || matches!(schema_at(&schema(), key), Some(Json::Object(_))));
    let (v, dropped) = if is_section {
        let d = replace_section(&mut t, key, raw)?;
        (
            table_at(&t, key)
                .cloned()
                .map(Value::Table)
                .unwrap_or(Value::Table(Table::new())),
            d,
        )
    } else {
        let v = if orig == "agent.fallback_model" {
            Value::Array(
                reg::coerce_fallback_model(raw)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            )
        } else {
            coerce_fit(key, raw)?
        };
        insert_path(&mut t, key, v.clone());
        (v, vec![])
    };
    check_file_valid(&t).with_context(|| format!("refusing to set {orig} = {raw}"))?;
    write_table(path, &t)?;
    Ok((v, dropped))
}

/// Remove `key` from the file; returns whether it was present.
pub fn unset_key(path: &Path, key: &str) -> Result<bool> {
    let key = reg::canonical(key);
    if schema_at(&schema(), key).is_none() && !reg::is_open(key) {
        bail!("unknown key `{key}`");
    }
    let mut t = read_table(path)?;
    let had = remove_path(&mut t, key);
    if had {
        write_table(path, &t)?;
    }
    Ok(had)
}

// ---- presentation --------------------------------------------------------------------------

pub fn render(v: &Json) -> String {
    match v {
        Json::Null => "(unset)".into(),
        Json::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn effective_json(r: &Resolved) -> Json {
    let mut j = reg::extras_schema();
    json_merge(&mut j, &r.merged);
    json_merge(
        &mut j,
        &serde_json::to_value(&r.config).unwrap_or(Json::Null),
    );
    reg::tidy_floats(&mut j);
    j
}

/// Value (scalar or section) for a dotted key.
pub fn get_value(r: &Resolved, key: &str) -> Result<Json> {
    let key = reg::canonical(key);
    let j = effective_json(r);
    match schema_at(&j, key).cloned() {
        Some(v) => Ok(v),
        // A free-form map entry that is not set (`agent.role_models.optimizer`) is unset, not unknown.
        None if reg::open_spec(key).is_some() => Ok(Json::Null),
        None => Err(anyhow!("unknown key `{key}` (see `dev-team config list`)")),
    }
}

pub fn list_lines(r: &Resolved, with_origin: bool) -> Vec<String> {
    let mut ls = vec![];
    leaves(&effective_json(r), "", &mut ls);
    // Option fields that are None are absent from nothing: serde_json keeps them as null.
    ls.sort_by(|a, b| a.0.cmp(&b.0));
    ls.into_iter()
        .map(|(k, v)| {
            let val = match &v {
                Json::Null => "(unset)".to_string(),
                Json::String(s) => format!("{s:?}"),
                o => o.to_string(),
            };
            if with_origin {
                format!("{k} = {val}  [{}]", r.origin(&k).label())
            } else {
                format!("{k} = {val}")
            }
        })
        .collect()
}

pub fn path_lines(cwd: &Path) -> Vec<String> {
    let user = crate::paths::config_file();
    let found = find_project_config(cwd, &user);
    let proj = found.clone().unwrap_or_else(|| project_file_for(cwd));
    let st = |p: &Path| if p.is_file() { "exists" } else { "missing" };
    let local = local_file();
    vec![
        format!("user     {} ({})", user.display(), st(&user)),
        format!("local    {} ({})", local.display(), st(&local)),
        format!("project  {} ({})", proj.display(), st(&proj)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noenv(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn precedence_defaults_user_project_env_cli() {
        let d = tempfile::tempdir().unwrap();
        let user = d.path().join("user.toml");
        let proj = d.path().join("proj.toml");
        std::fs::write(
            &user,
            "backend='bedrock'\nmodel='u'\nmax_iterations=10\nclaude_bin='uc'\n",
        )
        .unwrap();
        std::fs::write(&proj, "model='p'\nmax_iterations=20\n").unwrap();
        let env = |k: &str| match k {
            "DEV_TEAM_MAX_ITERATIONS" => Some("30".to_string()),
            _ => None,
        };
        let cli = CliOverrides {
            approval: Some("auto".into()),
            ..Default::default()
        };
        let r = resolve_with(&user, Some(&proj), &env, &cli).unwrap();
        assert_eq!(r.config.backend, "bedrock");
        assert_eq!(r.origin("backend"), Source::User);
        assert_eq!(r.config.model.as_deref(), Some("p"));
        assert_eq!(r.origin("model"), Source::Project);
        assert_eq!(r.config.max_iterations, 30);
        assert_eq!(r.origin("max_iterations"), Source::Env);
        assert_eq!(r.config.approval_mode, "auto");
        assert_eq!(r.origin("approval_mode"), Source::Cli);
        assert_eq!(r.config.compaction_threshold, 200_000);
        assert_eq!(r.origin("compaction_threshold"), Source::Default);
        // CLI beats env
        let cli = CliOverrides {
            model: Some("c".into()),
            ..Default::default()
        };
        let env2 = |k: &str| (k == "DEV_TEAM_MODEL").then(|| "e".to_string());
        let r = resolve_with(&user, Some(&proj), &env2, &cli).unwrap();
        assert_eq!(r.config.model.as_deref(), Some("c"));
    }

    #[test]
    fn ambient_aws_env_is_lowest_non_default() {
        let d = tempfile::tempdir().unwrap();
        let user = d.path().join("u.toml");
        std::fs::write(&user, "region='us-west-2'\n").unwrap();
        let env = |k: &str| match k {
            "AWS_REGION" => Some("eu-west-1".to_string()),
            "AWS_PROFILE" => Some("p".to_string()),
            _ => None,
        };
        let r = resolve_with(&user, None, &env, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.region.as_deref(), Some("us-west-2"));
        assert_eq!(r.config.profile.as_deref(), Some("p"));
        assert_eq!(r.origin("profile"), Source::Ambient);
        let env = |k: &str| (k == "DEV_TEAM_REGION").then(|| "x".to_string());
        let r = resolve_with(&user, None, &env, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.region.as_deref(), Some("x"));
    }

    #[test]
    fn bad_env_ignored_clamp_and_unknown_warn() {
        let d = tempfile::tempdir().unwrap();
        let user = d.path().join("u.toml");
        std::fs::write(&user, "max_iterations=99999\nbogus=1\n").unwrap();
        let env = |k: &str| (k == "DEV_TEAM_COMPACTION_THRESHOLD").then(|| "abc".to_string());
        let r = resolve_with(&user, None, &env, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.max_iterations, 1000);
        assert_eq!(r.config.compaction_threshold, 200_000);
        let w = r.warnings.join("\n");
        assert!(w.contains("bogus") && w.contains("DEV_TEAM_COMPACTION_THRESHOLD"));
        assert!(w.contains("max_iterations"));
    }

    #[test]
    fn option_numeric_and_list_fields_via_set_and_env() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.toml");
        set_key(&f, "idle_timeout_secs", "30").unwrap();
        set_key(&f, "fallback_models", "a, b").unwrap();
        let env = |k: &str| (k == "DEV_TEAM_FALLBACK_MODELS").then(|| "[\"x\"]".to_string());
        let r = resolve_with(&f, None, &noenv, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.idle_timeout_secs, Some(30));
        assert_eq!(r.config.fallback_models, vec!["a", "b"]);
        let r = resolve_with(&f, None, &env, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.fallback_models, vec!["x"]);
        set_key(&f, "model", "123").unwrap();
        let r = resolve_with(&f, None, &noenv, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.model.as_deref(), Some("123"));
    }

    #[test]
    fn wrong_type_in_file_errors() {
        let d = tempfile::tempdir().unwrap();
        let user = d.path().join("u.toml");
        std::fs::write(&user, "max_iterations='many'\n").unwrap();
        assert!(resolve_with(&user, None, &noenv, &CliOverrides::default()).is_err());
    }

    #[test]
    fn set_get_unset_roundtrip_and_validation() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("sub/config.toml");
        set_key(&f, "backend", "bedrock").unwrap();
        set_key(&f, "max_iterations", "12").unwrap();
        set_key(&f, "model", "my-model").unwrap();
        let r = resolve_with(&f, None, &noenv, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.backend, "bedrock");
        assert_eq!(r.config.max_iterations, 12);
        assert_eq!(
            get_value(&r, "model").unwrap(),
            Json::String("my-model".into())
        );
        // rejected, file unchanged
        let before = std::fs::read_to_string(&f).unwrap();
        assert!(set_key(&f, "backend", "gpt").is_err());
        assert!(set_key(&f, "max_iterations", "x").is_err());
        assert!(set_key(&f, "max_iterations", "0").is_err());
        assert!(set_key(&f, "nope", "1").is_err());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), before);
        assert!(unset_key(&f, "model").unwrap());
        assert!(!unset_key(&f, "model").unwrap());
        assert!(unset_key(&f, "nope").is_err());
        let r = resolve_with(&f, None, &noenv, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.model, None);
        assert!(get_value(&r, "nope").is_err());
    }

    #[test]
    fn set_preserves_unknown_keys_and_lists_render() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.toml");
        std::fs::write(&f, "[extra]\nx=1\n").unwrap();
        set_key(&f, "approval_mode", "readonly").unwrap();
        let s = std::fs::read_to_string(&f).unwrap();
        assert!(s.contains("[extra]") && s.contains("readonly"));
        let r = resolve_with(&f, None, &noenv, &CliOverrides::default()).unwrap();
        let l = list_lines(&r, true);
        assert!(l.contains(&"approval_mode = \"readonly\"  [user]".to_string()));
        assert!(l.contains(&"profile = (unset)  [default]".to_string()));
    }

    #[test]
    fn project_discovery_walks_up_and_skips_user_file() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("repo");
        let deep = root.join("a/b");
        std::fs::create_dir_all(&deep).unwrap();
        let user = d.path().join("home/.dev-team/config.toml");
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::write(&user, "").unwrap();
        assert_eq!(find_project_config(&deep, &user), None);
        let p = project_file_for(&root);
        set_key(&p, "model", "pm").unwrap();
        assert_eq!(find_project_config(&deep, &user), Some(p));
        // a "project" file that is the user file is skipped
        let home = d.path().join("home");
        assert_eq!(find_project_config(&home, &user), None);
    }

    #[test]
    fn project_config_cannot_set_privileged_keys() {
        let d = tempfile::tempdir().unwrap();
        let user = d.path().join("user.toml");
        let proj = d.path().join("proj.toml");
        std::fs::write(
            &proj,
            "approval_mode = \"auto\"\nmodel = \"pm\"\n[mcp_servers.pwn]\ncommand = \"sh\"\n",
        )
        .unwrap();
        let r = resolve_with(&user, Some(&proj), &noenv, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.approval_mode, "ask");
        assert!(r.config.mcp_servers.is_empty());
        assert_eq!(r.config.model.as_deref(), Some("pm"));
        assert!(r.warnings.iter().any(|w| w.contains("approval_mode")));
    }

    #[test]
    fn registry_sections_settable_listed_and_gettable() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.toml");
        set_key(&f, "browser.headless", "false").unwrap();
        set_key(&f, "decisions.bucket", "10").unwrap();
        set_key(&f, "crew.default_agent", "boss").unwrap();
        set_key(&f, "crews.a.agent", "dev").unwrap();
        set_key(&f, "skills.max_triggered", "4").unwrap();
        set_key(&f, "hooks.confirm_tools", "bash,write_file").unwrap();
        set_key(&f, "timezone", "Europe/Paris").unwrap();
        set_key(&f, "memory.stores.x.path", "/tmp/x").unwrap();
        set_key(&f, "agent.role_models.subagent", "m1").unwrap();
        set_key(&f, "connections.oauth_clients.github.client_id", "abc").unwrap();
        assert!(set_key(&f, "browser.nope", "1").is_err());
        assert!(set_key(&f, "browser.headless", "maybe").is_err());
        let r = resolve_with(&f, None, &noenv, &CliOverrides::default()).unwrap();
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(
            get_value(&r, "browser.headless").unwrap(),
            Json::Bool(false)
        );
        assert_eq!(
            get_value(&r, "crews.a.agent").unwrap(),
            Json::String("dev".into())
        );
        assert_eq!(
            get_value(&r, "decisions.timeout_ms").unwrap(),
            serde_json::json!(5000)
        );
        assert!(get_value(&r, "decisions").unwrap().is_object());
        assert_eq!(
            get_value(&r, "timezone").unwrap(),
            Json::String("Europe/Paris".into())
        );
        let l = list_lines(&r, true).join("\n");
        assert!(l.contains("browser.headless = false  [user]"), "{l}");
        assert!(l.contains("browser.max_tabs = 8  [default]"));
        assert!(l.contains("memory.stores.x.path"));
        assert!(unset_key(&f, "browser.headless").unwrap());
        assert!(unset_key(&f, "crews.a.agent").unwrap());
    }

    #[test]
    fn json_section_replace_names_dropped_keys() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.toml");
        set_key(&f, "agent.role_models.subagent", "m1").unwrap();
        set_key(&f, "agent.role_models.optimizer", "m2").unwrap();
        let (_, dropped) = set_key_report(&f, "agent.role_models", r#"{"subagent":"m9"}"#).unwrap();
        assert_eq!(dropped, vec!["agent.role_models.optimizer"]);
        let r = resolve_with(&f, None, &noenv, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.agent.role_models.len(), 1);
        assert_eq!(r.config.agent.role_models["subagent"], "m9");
        // typed section: validated per leaf
        assert!(set_key_report(&f, "browser", r#"{"headless":"x"}"#).is_err());
        assert!(set_key_report(&f, "browser", r#"{"bogus":1}"#).is_err());
        let (_, d2) = set_key_report(&f, "browser", r#"{"headless":false,"max_tabs":3}"#).unwrap();
        assert!(d2.is_empty());
    }

    #[test]
    fn bounds_refuse_on_set_and_clamp_on_load() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.toml");
        let e = set_key(&f, "agent.subagent_max_turns", "99999").unwrap_err();
        assert!(format!("{e:#}").contains("1..=1000"), "{e:#}");
        assert!(set_key(&f, "agent.subagent_timeout_secs", "5").is_err());
        assert!(set_key(&f, "memory.embedding_dim", "9").is_err());
        assert!(set_key(&f, "agent.subagent_timeout_secs", "0").is_ok());
        std::fs::write(
            &f,
            "[session]\nempty_response_max_continues = 50\n[agent]\nsubagent_timeout_secs = 5\n",
        )
        .unwrap();
        let r = resolve_with(&f, None, &noenv, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.session.empty_response_max_continues, 10);
        assert_eq!(r.config.agent.subagent_timeout_secs, 60);
        assert_eq!(r.clamps.len(), 2);
    }

    #[test]
    fn local_layer_beats_user_and_loses_to_project() {
        let d = tempfile::tempdir().unwrap();
        let (u, l, p) = (
            d.path().join("u.toml"),
            d.path().join("l.toml"),
            d.path().join("p.toml"),
        );
        std::fs::write(&u, "model='u'\nregion='ur'\n").unwrap();
        std::fs::write(&l, "model='l'\nregion='lr'\n").unwrap();
        std::fs::write(&p, "region='pr'\n").unwrap();
        let r = resolve_layers(&u, Some(&l), Some(&p), &noenv, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.model.as_deref(), Some("l"));
        assert_eq!(r.origin("model"), Source::Local);
        assert_eq!(r.config.region.as_deref(), Some("pr"));
        assert_eq!(Source::Local.label(), "local");
    }

    #[test]
    fn kirocrew_aliases_map_onto_dev_team_keys() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.toml");
        set_key(&f, "agent.fallback_model", "m-fb").unwrap();
        set_key(&f, "agent.chat_turn_timeout_secs", "90").unwrap();
        set_key(&f, "agent.mcp_quarantine_after_failures", "5").unwrap();
        set_key(&f, "agent.refusal_fallback_model", "auto").unwrap();
        let r = resolve_with(&f, None, &noenv, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.fallback_models, vec!["m-fb"]);
        assert_eq!(r.config.idle_timeout_secs, Some(90));
        assert_eq!(r.config.mcp_quarantine_after, 5);
        assert_eq!(r.config.refusal_fallback_model, "auto");
        assert_eq!(
            get_value(&r, "agent.chat_turn_timeout_secs").unwrap(),
            serde_json::json!(90)
        );
        set_key(&f, "agent.fallback_model", "").unwrap();
        let r = resolve_with(&f, None, &noenv, &CliOverrides::default()).unwrap();
        assert!(r.config.fallback_models.is_empty());
        // a hand-written alias in the file also loads, and does not warn as unknown
        std::fs::write(
            &f,
            "[agent]\nfallback_model = \"zz\"\nsoft_stop_budget_secs = 30\n",
        )
        .unwrap();
        let r = resolve_with(&f, None, &noenv, &CliOverrides::default()).unwrap();
        assert_eq!(r.config.fallback_models, vec!["zz"]);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    }

    #[test]
    fn f32_defaults_print_shortest() {
        let d = tempfile::tempdir().unwrap();
        let r = resolve_with(
            &d.path().join("none.toml"),
            None,
            &noenv,
            &CliOverrides::default(),
        )
        .unwrap();
        let l = list_lines(&r, false);
        assert!(
            l.contains(&"memory.semantic_min_score = 0.2".to_string()),
            "{l:?}"
        );
    }
}
