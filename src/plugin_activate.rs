//! Turning installed Agent Plugins on and off. Discovery (`plugins.rs`) is read-only; this adds an
//! enabled-set under the dev-team home, and feeds an enabled plugin's MCP servers and skills to the
//! MCP client and the skill loader. Enabled servers stay subject to quarantine and approval.
use crate::plugins::{self, PluginRecord};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub fn state_file(home: &Path) -> PathBuf {
    home.join("plugins-enabled.json")
}

pub fn enabled(home: &Path) -> BTreeSet<String> {
    std::fs::read(state_file(home))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| {
            v["enabled"].as_array().map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn save(home: &Path, set: &BTreeSet<String>) -> Result<()> {
    std::fs::create_dir_all(home)?;
    crate::store::atomic_write(
        &state_file(home),
        serde_json::to_string_pretty(&json!({"enabled": set}))?.as_bytes(),
    )
}

fn find(powers: &Path, name: &str) -> Result<PluginRecord> {
    plugins::discover_in(powers)
        .plugins
        .into_iter()
        .find(|p| p.name == name)
        .ok_or_else(|| anyhow!("no installed plugin `{name}` (see `dev-team plugins list`)"))
}

/// Enable `name`; refuses plugins that are invalid or not plugins at all.
pub fn enable(powers: &Path, home: &Path, name: &str) -> Result<String> {
    let rec = find(powers, name)?;
    if rec.state == "invalid" || rec.state == "not-a-plugin" {
        bail!(
            "`{name}` cannot be enabled: {} ({})",
            rec.state,
            rec.reason.unwrap_or_default()
        );
    }
    let mut set = enabled(home);
    let fresh = set.insert(name.to_string());
    save(home, &set)?;
    Ok(format!(
        "{} `{name}`: {} MCP server(s), {} skill(s){}",
        if fresh { "enabled" } else { "already enabled" },
        rec.servers.len(),
        rec.skills.len(),
        if rec.servers.is_empty() {
            ""
        } else {
            " (servers start through the normal MCP gates: quarantine and approval mode)"
        }
    ))
}

pub fn disable(home: &Path, name: &str) -> Result<String> {
    let mut set = enabled(home);
    if !set.remove(name) {
        bail!("plugin `{name}` is not enabled");
    }
    save(home, &set)?;
    Ok(format!("disabled `{name}`"))
}

/// Mark enabled plugins `on` in a discovery result.
pub fn apply_state(d: &mut plugins::Discovery, home: &Path) {
    let on = enabled(home);
    for p in &mut d.plugins {
        if on.contains(&p.name) && p.state == "off" {
            p.state = "on".into();
            p.loaded = true;
        }
    }
}

/// `<plugin>-<server>` entries from enabled plugins' `mcp.json`, stdio servers rooted in the
/// plugin folder.
pub fn active_servers(powers: &Path, home: &Path) -> Vec<(String, Value)> {
    let mut out = vec![];
    for name in enabled(home) {
        let root = powers.join("installed").join(&name);
        let rec = plugins::inspect_plugin(&name, &root);
        if rec.state != "off" || rec.servers.is_empty() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(root.join("mcp.json")) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
            continue;
        };
        let Some(m) = v.get("mcpServers").and_then(Value::as_object) else {
            continue;
        };
        for s in &rec.servers {
            if let Some(mut e) = m.get(&s.name).cloned() {
                if let Some(o) = e.as_object_mut() {
                    if o.contains_key("command") && !o.contains_key("cwd") {
                        o.insert("cwd".into(), json!(root.display().to_string()));
                    }
                }
                out.push((format!("{name}-{}", s.name), e));
            }
        }
    }
    out
}

/// `skills/` folders of enabled plugins.
pub fn active_skill_dirs(powers: &Path, home: &Path) -> Vec<PathBuf> {
    enabled(home)
        .into_iter()
        .filter_map(|n| {
            let root = powers.join("installed").join(&n);
            let rec = plugins::inspect_plugin(&n, &root);
            (rec.state == "off" && !rec.skills.is_empty()).then(|| root.join("skills"))
        })
        .collect()
}

/// Validate one plugin folder (or every installed plugin); issues are listed, failures counted.
pub fn validate(powers: &Path, path: Option<&Path>) -> (String, usize) {
    let recs: Vec<PluginRecord> = match path {
        Some(p) => {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            vec![plugins::inspect_plugin(&name, p)]
        }
        None => plugins::discover_in(powers).plugins,
    };
    let mut out = String::new();
    let mut bad = 0;
    for r in &recs {
        let ok = r.state == "off" || r.state == "on";
        if !ok {
            bad += 1;
        }
        out += &format!(
            "{} {}{}\n",
            if ok { "ok  " } else { "FAIL" },
            r.name,
            r.reason
                .as_ref()
                .map(|x| format!(": {x}"))
                .unwrap_or_default()
        );
        for i in &r.issues {
            out += &format!("  {}/{}: {}\n", i.component, i.entry, i.message);
        }
    }
    if recs.is_empty() {
        out += "no plugins to validate\n";
    }
    (out, bad)
}

pub fn info(powers: &Path, home: &Path, name: &str) -> Result<Value> {
    let mut rec = find(powers, name)?;
    if enabled(home).contains(name) && rec.state == "off" {
        rec.state = "on".into();
        rec.loaded = true;
    }
    Ok(serde_json::to_value(&rec)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make(powers: &Path, name: &str, with_mcp: bool) {
        let root = powers.join("installed").join(name);
        std::fs::create_dir_all(root.join("skills/greet")).unwrap();
        std::fs::write(
            root.join("plugin.json"),
            format!(
                r#"{{"$schema":"{}","name":"{name}","version":"1.0.0","description":"d"}}"#,
                plugins::MANIFEST_SCHEMA
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("skills/greet/SKILL.md"),
            "---\nname: greet\ndescription: say hi\n---\nhello\n",
        )
        .unwrap();
        if with_mcp {
            std::fs::write(
                root.join("mcp.json"),
                format!(
                    r#"{{"$schema":"{}","mcpServers":{{"srv":{{"type":"streamable-http","url":"https://h.example/mcp"}}}}}}"#,
                    plugins::MCP_SCHEMA
                ),
            )
            .unwrap();
        }
        let idx = powers.join("installed.json");
        let mut names: Vec<Value> = std::fs::read(&idx)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v["installedPowers"].as_array().cloned())
            .unwrap_or_default();
        names.push(json!({"name": name}));
        std::fs::write(&idx, json!({"installedPowers": names}).to_string()).unwrap();
    }

    #[test]
    fn enable_disable_and_activation() {
        let d = tempfile::tempdir().unwrap();
        let (powers, home) = (d.path().join("powers"), d.path().join("home"));
        make(&powers, "demo", true);
        assert!(active_servers(&powers, &home).is_empty());
        assert!(enable(&powers, &home, "ghost").is_err());
        let msg = enable(&powers, &home, "demo").unwrap();
        assert!(
            msg.contains("1 MCP server") && msg.contains("1 skill"),
            "{msg}"
        );
        assert!(enable(&powers, &home, "demo").unwrap().contains("already"));
        let s = active_servers(&powers, &home);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].0, "demo-srv");
        assert_eq!(s[0].1["url"], "https://h.example/mcp");
        assert_eq!(active_skill_dirs(&powers, &home).len(), 1);
        let mut disc = plugins::discover_in(&powers);
        apply_state(&mut disc, &home);
        assert_eq!(disc.plugins[0].state, "on");
        assert_eq!(info(&powers, &home, "demo").unwrap()["state"], "on");
        assert_eq!(disable(&home, "demo").unwrap(), "disabled `demo`");
        assert!(disable(&home, "demo").is_err());
        assert!(
            active_servers(&powers, &home).is_empty()
                && active_skill_dirs(&powers, &home).is_empty()
        );
    }

    #[test]
    fn invalid_plugins_cannot_be_enabled_and_validate_reports() {
        let d = tempfile::tempdir().unwrap();
        let (powers, home) = (d.path().join("powers"), d.path().join("home"));
        make(&powers, "demo", false);
        let bad = powers.join("installed/broken");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("plugin.json"), "{nope").unwrap();
        std::fs::write(
            powers.join("installed.json"),
            r#"{"installedPowers":[{"name":"demo"},{"name":"broken"}]}"#,
        )
        .unwrap();
        assert!(enable(&powers, &home, "broken").is_err());
        let (txt, nbad) = validate(&powers, None);
        assert_eq!(nbad, 1);
        assert!(
            txt.contains("ok   demo") && txt.contains("FAIL broken"),
            "{txt}"
        );
        let (one, n) = validate(&powers, Some(&powers.join("installed/demo")));
        assert_eq!((n, one.contains("ok   demo")), (0, true));
    }
}
