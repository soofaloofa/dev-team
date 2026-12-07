//! Hand-managing MCP servers: `mcp add|remove|enable|disable`, the user-level `mcp.json`,
//! the probe cache and the sign-in hint. Entries are validated with the same parser the client
//! uses, so what `add` accepts is what the client will launch.
use crate::mcp_client::{Origin, ServerSpec};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where a server entry lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// `[mcp_servers.<name>]` in the user `config.toml`.
    Config,
    /// `<home>/mcp.json`.
    UserJson,
    /// `<cwd>/.mcp.json` (needs `mcp approve`).
    ProjectJson,
}

pub fn user_mcp_file(home: &Path) -> PathBuf {
    home.join("mcp.json")
}
pub fn probe_cache_file(home: &Path) -> PathBuf {
    home.join("mcp-probe.json")
}

/// `K=V` pairs into a map (first `=` splits; keys must be non-empty).
pub fn parse_pairs(items: &[String], what: &str) -> Result<BTreeMap<String, String>> {
    let mut m = BTreeMap::new();
    for i in items {
        let (k, v) = i
            .split_once('=')
            .ok_or_else(|| anyhow!("{what} `{i}` must look like KEY=VALUE"))?;
        if k.trim().is_empty() {
            bail!("{what} `{i}` has an empty key");
        }
        m.insert(k.trim().to_string(), v.to_string());
    }
    Ok(m)
}

/// Build one entry from flags. `command` and `url` are mutually exclusive.
pub fn build_entry(
    command: Option<&str>,
    args: &[String],
    env: &[String],
    url: Option<&str>,
    headers: &[String],
) -> Result<Value> {
    match (command, url) {
        (Some(_), Some(_)) => bail!("--command and --url are mutually exclusive"),
        (None, None) => bail!("give --command (stdio) or --url (http)"),
        (Some(c), None) => {
            if !headers.is_empty() {
                bail!("--header only applies to --url servers");
            }
            let mut e = json!({"command": c});
            if !args.is_empty() {
                e["args"] = json!(args);
            }
            let env = parse_pairs(env, "--env")?;
            if !env.is_empty() {
                e["env"] = json!(env);
            }
            Ok(e)
        }
        (None, Some(u)) => {
            if !args.is_empty() || !env.is_empty() {
                bail!("--arg/--env only apply to --command servers");
            }
            let mut e = json!({"url": u});
            let h = parse_pairs(headers, "--header")?;
            if !h.is_empty() {
                e["headers"] = json!(h);
            }
            Ok(e)
        }
    }
}

/// A server name usable as a config key and tool prefix.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Validate one entry the way the client would parse it. `${VAR}` references are left alone.
pub fn validate_entry(name: &str, v: &Value) -> Result<()> {
    if !valid_name(name) {
        bail!("invalid server name `{name}` (letters, digits, `-`, `_`; max 64)");
    }
    if name == crate::mcp_client::RESERVED_NAME {
        bail!("`{name}` is a reserved server name");
    }
    let o = v
        .as_object()
        .ok_or_else(|| anyhow!("server `{name}`: entry must be an object"))?;
    if o.contains_key("command") && o.contains_key("url") {
        bail!("server `{name}`: `command` and `url` are mutually exclusive");
    }
    if let Some(u) = o.get("url").and_then(Value::as_str) {
        if !(u.starts_with("http://") || u.starts_with("https://") || u.starts_with("${")) {
            bail!("server `{name}`: url must be http(s)");
        }
    }
    // Keep `${VAR}` placeholders valid by expanding them to a harmless token.
    ServerSpec::parse_with(name, v, Origin::Config, &|_| Some("x".into()))
        .map(|_| ())
        .map_err(|e| anyhow!("{e:#}"))
}

/// Parse a pasted block: `{"mcpServers": {...}}`, a bare `{name: {...}}` map, or (with `name`)
/// a single entry. Every entry is validated before any is returned.
pub fn parse_block(text: &str, single_name: Option<&str>) -> Result<Vec<(String, Value)>> {
    let v: Value = serde_json::from_str(text).context("--json is not valid JSON")?;
    let obj = v
        .as_object()
        .ok_or_else(|| anyhow!("--json must be an object"))?;
    let entries: Vec<(String, Value)> = if obj.contains_key("command") || obj.contains_key("url") {
        let n = single_name.ok_or_else(|| anyhow!("a single entry needs a <name> argument"))?;
        vec![(n.to_string(), v.clone())]
    } else {
        let inner = obj
            .get("mcpServers")
            .or_else(|| obj.get("mcp_servers"))
            .and_then(Value::as_object)
            .unwrap_or(obj);
        inner.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    };
    if entries.is_empty() {
        bail!("no servers found in --json");
    }
    let mut problems = vec![];
    for (n, e) in &entries {
        if let Err(err) = validate_entry(n, e) {
            problems.push(format!("{err:#}"));
        }
    }
    if !problems.is_empty() {
        bail!("nothing added:\n  {}", problems.join("\n  "));
    }
    Ok(entries)
}

fn read_json_servers(path: &Path) -> Result<Map<String, Value>> {
    match std::fs::read_to_string(path) {
        Ok(t) if t.trim().is_empty() => Ok(Map::new()),
        Ok(t) => {
            let v: Value =
                serde_json::from_str(&t).with_context(|| format!("parse {}", path.display()))?;
            Ok(v.get("mcpServers")
                .or_else(|| v.get("mcp_servers"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| v.as_object().cloned().unwrap_or_default()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(anyhow!(e).context(format!("read {}", path.display()))),
    }
}

fn write_json_servers(path: &Path, servers: Map<String, Value>) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let body = serde_json::to_string_pretty(&json!({"mcpServers": servers}))?;
    crate::store::atomic_write(path, body.as_bytes())
}

/// Every server entry the file at `place` holds.
pub fn read_place(
    place: Place,
    cfg_file: &Path,
    home: &Path,
    cwd: &Path,
) -> Result<Map<String, Value>> {
    match place {
        Place::Config => {
            let t = crate::config_layers::read_user_table(cfg_file)?;
            let m = t
                .get("mcp_servers")
                .and_then(|v| v.as_table())
                .map(|t| serde_json::to_value(t).unwrap_or(Value::Null))
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            Ok(m)
        }
        Place::UserJson => read_json_servers(&user_mcp_file(home)),
        Place::ProjectJson => read_json_servers(&crate::mcp_client::project_mcp_file(cwd)),
    }
}

fn write_place(
    place: Place,
    cfg_file: &Path,
    home: &Path,
    cwd: &Path,
    servers: Map<String, Value>,
) -> Result<()> {
    match place {
        Place::Config => crate::config_layers::edit_table(cfg_file, |t| {
            if servers.is_empty() {
                t.remove("mcp_servers");
            } else {
                let v = toml::Value::try_from(Value::Object(servers.clone()))
                    .context("server entry has a value TOML cannot hold")?;
                t.insert("mcp_servers".into(), v);
            }
            Ok(())
        }),
        Place::UserJson => write_json_servers(&user_mcp_file(home), servers),
        Place::ProjectJson => {
            write_json_servers(&crate::mcp_client::project_mcp_file(cwd), servers)
        }
    }
}

/// Find which place defines `name` (config, then user json, then project json).
pub fn locate(name: &str, cfg_file: &Path, home: &Path, cwd: &Path) -> Result<Option<Place>> {
    for p in [Place::Config, Place::UserJson, Place::ProjectJson] {
        if read_place(p, cfg_file, home, cwd)?.contains_key(name) {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

/// Add entries atomically: all validated, none may already exist anywhere (unless `force`).
pub fn add_servers(
    place: Place,
    entries: Vec<(String, Value)>,
    force: bool,
    cfg_file: &Path,
    home: &Path,
    cwd: &Path,
) -> Result<Vec<String>> {
    let mut seen = std::collections::HashSet::new();
    for (n, e) in &entries {
        validate_entry(n, e)?;
        if !seen.insert(n.clone()) {
            bail!("`{n}` appears twice in the block");
        }
        if !force {
            if let Some(p) = locate(n, cfg_file, home, cwd)? {
                bail!("server `{n}` already exists ({p:?}); pass --force to replace it");
            }
        }
    }
    let mut servers = read_place(place, cfg_file, home, cwd)?;
    let names: Vec<String> = entries.iter().map(|(n, _)| n.clone()).collect();
    for (n, e) in entries {
        servers.insert(n, e);
    }
    write_place(place, cfg_file, home, cwd, servers)?;
    Ok(names)
}

pub fn remove_server(name: &str, cfg_file: &Path, home: &Path, cwd: &Path) -> Result<Place> {
    let place = locate(name, cfg_file, home, cwd)?
        .ok_or_else(|| anyhow!("no MCP server `{name}` in config.toml, mcp.json or .mcp.json"))?;
    let mut servers = read_place(place, cfg_file, home, cwd)?;
    servers.remove(name);
    write_place(place, cfg_file, home, cwd, servers)?;
    Ok(place)
}

/// Enable/disable a whole server, or one tool of it (`tool`) through `disabledTools`.
pub fn set_enabled(
    name: &str,
    enabled: bool,
    tool: Option<&str>,
    cfg_file: &Path,
    home: &Path,
    cwd: &Path,
) -> Result<String> {
    let place = locate(name, cfg_file, home, cwd)?
        .ok_or_else(|| anyhow!("no MCP server `{name}` in config.toml, mcp.json or .mcp.json"))?;
    let mut servers = read_place(place, cfg_file, home, cwd)?;
    let entry = servers
        .get_mut(name)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow!("server `{name}` is not an object"))?;
    let msg = match tool {
        None => {
            if enabled {
                entry.remove("disabled");
            } else {
                entry.insert("disabled".into(), json!(true));
            }
            format!("{} `{name}`", if enabled { "enabled" } else { "disabled" })
        }
        Some(t) => {
            let key = if entry.contains_key("disabled_tools") {
                "disabled_tools"
            } else {
                "disabledTools"
            };
            let mut list: Vec<String> = entry
                .get(key)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if enabled {
                list.retain(|x| x != t);
            } else if !list.iter().any(|x| x == t) {
                list.push(t.to_string());
            }
            if list.is_empty() {
                entry.remove(key);
            } else {
                entry.insert(key.into(), json!(list));
            }
            format!(
                "{} tool `{t}` of `{name}`",
                if enabled { "enabled" } else { "disabled" }
            )
        }
    };
    write_place(place, cfg_file, home, cwd, servers)?;
    Ok(msg)
}

/// Servers from `<home>/mcp.json`, for `load_specs` (a bad file yields a warning, not an error).
pub fn load_user_servers(home: &Path) -> (Vec<(String, Value)>, Option<String>) {
    let p = user_mcp_file(home);
    match read_json_servers(&p) {
        Ok(m) => (m.into_iter().collect(), None),
        Err(e) => (vec![], Some(format!("{}: {e:#}", p.display()))),
    }
}

// ---- probe cache ------------------------------------------------------------------------------

/// Record one probe outcome (`probeMode` is `handshake` when the server answered live).
pub fn record_probe(home: &Path, name: &str, status: &str, tools: Option<usize>, mode: &str) {
    let p = probe_cache_file(home);
    let mut m: Map<String, Value> = std::fs::read(&p)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    m.insert(
        name.to_string(),
        json!({
            "probedAt": chrono::Utc::now().to_rfc3339(),
            "probeMode": mode,
            "status": status,
            "tools": tools,
        }),
    );
    let _ = crate::store::atomic_write(
        &p,
        serde_json::to_string_pretty(&Value::Object(m))
            .unwrap_or_default()
            .as_bytes(),
    );
}

pub fn read_probe_cache(home: &Path) -> Map<String, Value> {
    std::fs::read(probe_cache_file(home))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Operator hint for a probe status.
pub fn status_hint(name: &str, status: &str) -> Option<String> {
    (status == "needs_auth").then(|| format!("needs sign-in (dev-team connections connect {name})"))
}

/// Per-server probe timeout: `mcp_probe_timeout_secs` clamped 5..=120, stdio gets 4x.
pub fn probe_timeout(cfg_secs: u64, stdio: bool) -> std::time::Duration {
    let base = cfg_secs.clamp(5, 120);
    std::time::Duration::from_secs(if stdio { base * 4 } else { base })
}

/// SEL audit event for a quarantine reset.
pub fn audit_quarantine_reset(name: &str) {
    use crate::store::sel::{outcome, SecurityEvent, Sel};
    let ev = SecurityEvent::new(
        "mcp_probe_failures_reset",
        "mcp_quarantine_clear",
        outcome::INVOKED,
    )
    .with_source("cli")
    .with_downstream(name)
    .with_resources(name);
    let _ = Sel::default_location().append(ev);
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Env {
        _d: tempfile::TempDir,
        cfg: PathBuf,
        home: PathBuf,
        cwd: PathBuf,
    }
    fn env() -> Env {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let cwd = d.path().join("proj");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        Env {
            cfg: home.join("config.toml"),
            home,
            cwd,
            _d: d,
        }
    }

    #[test]
    fn entry_flags_are_exclusive_and_validated() {
        let e = build_entry(
            Some("npx"),
            &["-y".into(), "srv".into()],
            &["K=V=2".into()],
            None,
            &[],
        )
        .unwrap();
        assert_eq!(e["args"][1], "srv");
        assert_eq!(e["env"]["K"], "V=2");
        assert!(build_entry(Some("a"), &[], &[], Some("http://x"), &[]).is_err());
        assert!(build_entry(None, &[], &[], None, &[]).is_err());
        assert!(build_entry(Some("a"), &[], &[], None, &["H=1".into()]).is_err());
        assert!(build_entry(None, &["x".into()], &[], Some("http://x"), &[]).is_err());
        assert!(build_entry(Some("a"), &[], &["noequals".into()], None, &[]).is_err());
        assert!(validate_entry("ok", &json!({"url": "ftp://x"})).is_err());
        assert!(validate_entry(
            "ok",
            &json!({"url": "https://x/mcp", "headers": {"A": "${T}"}})
        )
        .is_ok());
        assert!(validate_entry("bad name", &json!({"command": "x"})).is_err());
        assert!(validate_entry("both", &json!({"command": "x", "url": "http://y"})).is_err());
    }

    #[test]
    fn pasted_block_is_atomic() {
        let ok = r#"{"mcpServers":{"a":{"command":"x"},"b":{"url":"https://h/mcp"}}}"#;
        assert_eq!(parse_block(ok, None).unwrap().len(), 2);
        let bad = r#"{"a":{"command":"x"},"b":{"url":"ftp://h"}}"#;
        let err = parse_block(bad, None).unwrap_err().to_string();
        assert!(
            err.contains("nothing added") && err.contains("http(s)"),
            "{err}"
        );
        assert!(parse_block(r#"{"command":"x"}"#, None).is_err());
        assert_eq!(
            parse_block(r#"{"command":"x"}"#, Some("solo")).unwrap()[0].0,
            "solo"
        );
        assert!(parse_block("[]", None).is_err());
    }

    #[test]
    fn add_remove_enable_across_places() {
        let e = env();
        let ent = vec![(
            "alpha".to_string(),
            json!({"command": "echo", "args": ["hi"]}),
        )];
        add_servers(Place::Config, ent.clone(), false, &e.cfg, &e.home, &e.cwd).unwrap();
        let toml = std::fs::read_to_string(&e.cfg).unwrap();
        assert!(toml.contains("[mcp_servers.alpha]"), "{toml}");
        // duplicates refused, even in another place; force replaces
        assert!(add_servers(Place::UserJson, ent.clone(), false, &e.cfg, &e.home, &e.cwd).is_err());
        add_servers(Place::Config, ent, true, &e.cfg, &e.home, &e.cwd).unwrap();
        // atomic: one bad name aborts the whole batch
        let batch = vec![
            ("good".to_string(), json!({"command": "x"})),
            ("alpha".to_string(), json!({"command": "y"})),
        ];
        assert!(add_servers(Place::UserJson, batch, false, &e.cfg, &e.home, &e.cwd).is_err());
        assert!(!user_mcp_file(&e.home).exists());
        // user json + project json
        add_servers(
            Place::UserJson,
            vec![("beta".into(), json!({"url": "https://h/mcp"}))],
            false,
            &e.cfg,
            &e.home,
            &e.cwd,
        )
        .unwrap();
        add_servers(
            Place::ProjectJson,
            vec![("gamma".into(), json!({"command": "z"}))],
            false,
            &e.cfg,
            &e.home,
            &e.cwd,
        )
        .unwrap();
        assert_eq!(
            locate("beta", &e.cfg, &e.home, &e.cwd).unwrap(),
            Some(Place::UserJson)
        );
        assert_eq!(
            locate("gamma", &e.cfg, &e.home, &e.cwd).unwrap(),
            Some(Place::ProjectJson)
        );
        // enable/disable server and tool
        assert!(set_enabled("alpha", false, None, &e.cfg, &e.home, &e.cwd)
            .unwrap()
            .contains("disabled"));
        assert!(std::fs::read_to_string(&e.cfg)
            .unwrap()
            .contains("disabled = true"));
        set_enabled("alpha", true, None, &e.cfg, &e.home, &e.cwd).unwrap();
        assert!(!std::fs::read_to_string(&e.cfg)
            .unwrap()
            .contains("disabled"));
        set_enabled("beta", false, Some("danger"), &e.cfg, &e.home, &e.cwd).unwrap();
        assert!(std::fs::read_to_string(user_mcp_file(&e.home))
            .unwrap()
            .contains("danger"));
        set_enabled("beta", true, Some("danger"), &e.cfg, &e.home, &e.cwd).unwrap();
        assert!(!std::fs::read_to_string(user_mcp_file(&e.home))
            .unwrap()
            .contains("danger"));
        // remove
        assert_eq!(
            remove_server("alpha", &e.cfg, &e.home, &e.cwd).unwrap(),
            Place::Config
        );
        assert!(remove_server("alpha", &e.cfg, &e.home, &e.cwd).is_err());
        let (u, w) = load_user_servers(&e.home);
        assert!(w.is_none() && u.len() == 1 && u[0].0 == "beta");
    }

    #[test]
    fn probe_cache_hint_and_timeouts() {
        let e = env();
        record_probe(&e.home, "s", "ok", Some(3), "handshake");
        let c = read_probe_cache(&e.home);
        assert_eq!(c["s"]["probeMode"], "handshake");
        assert_eq!(c["s"]["tools"], 3);
        assert!(c["s"]["probedAt"].as_str().unwrap().contains('T'));
        assert!(status_hint("notion", "needs_auth")
            .unwrap()
            .contains("connections connect notion"));
        assert!(status_hint("notion", "ok").is_none());
        assert_eq!(probe_timeout(15, false).as_secs(), 15);
        assert_eq!(probe_timeout(15, true).as_secs(), 60);
        assert_eq!(probe_timeout(1, false).as_secs(), 5);
        assert_eq!(probe_timeout(999, true).as_secs(), 480);
    }
}
