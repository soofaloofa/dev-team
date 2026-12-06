//! Agent Plugins (agent-plugins.org 1.0.0) discovery and validation. Read-only: nothing here
//! activates a plugin or starts a process.
//!
//! Powers home: `$KIRO_POWERS_HOME` or `~/.kiro/powers`, holding `installed.json`
//! (`{"installedPowers":[{"name":..}]}`) and `installed/<name>/` plugin roots.
//! `dev-team plugins list` renders [`discover`].
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const SCHEMA_PREFIX: &str = "https://agent-plugins.org/schemas/";
pub const MANIFEST_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
pub const MCP_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";
pub const MAX_JSON_BYTES: u64 = 256 * 1024;
pub const MAX_SKILL_BYTES: u64 = 1024 * 1024;
pub const MAX_INDEX_BYTES: u64 = 1024 * 1024;

const ALLOWED_FIELDS: &[&str] = &[
    "$schema",
    "name",
    "version",
    "description",
    "author",
    "homepage",
    "repository",
    "license",
    "keywords",
    "extensions",
];
const STRING_FIELDS: &[&str] = &[
    "version",
    "description",
    "homepage",
    "repository",
    "license",
];

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Issue {
    pub component: String,
    pub entry: String,
    pub message: String,
    pub failed: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ServerInfo {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
}

/// `invalid` | `not-a-plugin` | `off`.
#[derive(Debug, Clone, Serialize)]
pub struct PluginRecord {
    pub name: String,
    pub state: String,
    pub reason: Option<String>,
    pub failed: bool,
    pub legacy_power: bool,
    pub loaded: bool,
    pub version: Option<String>,
    pub description: Option<String>,
    pub servers: Vec<ServerInfo>,
    pub skills: Vec<SkillInfo>,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Discovery {
    pub plugins: Vec<PluginRecord>,
    pub index_error: Option<String>,
}

pub fn powers_home() -> PathBuf {
    if let Some(p) = std::env::var_os("KIRO_POWERS_HOME").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".kiro")
        .join("powers")
}

/// §5.5 plugin name: 1-64 of `[a-z0-9.-]`, alphanumeric at both ends, no `--` or `..`.
pub fn valid_plugin_name(n: &str) -> bool {
    let b = n.as_bytes();
    if b.is_empty() || b.len() > 64 {
        return false;
    }
    let end = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    end(b[0])
        && end(b[b.len() - 1])
        && b.iter().all(|&c| end(c) || c == b'-' || c == b'.')
        && !n.contains("--")
        && !n.contains("..")
}

/// Agent Skills name: 1-64 of `[a-z0-9-]`, no leading/trailing/double hyphen.
pub fn valid_skill_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b.iter()
            .all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        && !n.starts_with('-')
        && !n.ends_with('-')
        && !n.contains("--")
}

/// A name in `installed.json` must be one plain path segment.
pub fn plain_segment(n: &str) -> bool {
    !(n.is_empty()
        || n == "."
        || n == ".."
        || n.chars()
            .any(|c| matches!(c, '/' | '\\' | '\0' | ':') || c.is_control()))
}

/// True when `p` resolves (symlinks followed) to somewhere inside `root_real`.
pub fn resolves_within(p: &Path, root_real: &Path) -> bool {
    p.canonicalize().is_ok_and(|r| r.starts_with(root_real))
}

/// Minimal YAML-ish frontmatter: top-level `key: value` scalars between `---` fences.
/// Returns `None` when there is no frontmatter block.
pub fn frontmatter(text: &str) -> Option<BTreeMap<String, String>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut out = BTreeMap::new();
    let mut closed = false;
    let mut last: Option<String> = None;
    for l in lines {
        if l.trim_end() == "---" {
            closed = true;
            break;
        }
        if l.starts_with(char::is_whitespace) {
            // continuation of a folded/block scalar
            if let Some(k) = &last {
                let e = out.entry(k.clone()).or_insert_with(String::new);
                let t = l.trim();
                if !t.is_empty() {
                    if !e.is_empty() {
                        e.push(' ');
                    }
                    e.push_str(t);
                }
            }
            continue;
        }
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim().to_string();
            let v = v.trim();
            let v = if matches!(v, ">" | "|" | ">-" | "|-" | ">+" | "|+") {
                ""
            } else {
                v.trim_matches(|c| c == '"' || c == '\'')
            };
            out.insert(k.clone(), v.to_string());
            last = Some(k);
        }
    }
    closed.then_some(out)
}

fn read_bounded(path: &Path, max: u64) -> Result<String, (String, bool)> {
    let md = std::fs::metadata(path).map_err(|e| (format!("{:?}", e.kind()), true))?;
    if !md.is_file() {
        return Err(("not a regular file".into(), false));
    }
    if md.len() > max {
        return Err(("file is too large".into(), false));
    }
    match std::fs::read(path) {
        Ok(b) => String::from_utf8(b).map_err(|_| ("not UTF-8 text".to_string(), false)),
        Err(e) => Err((format!("{:?}", e.kind()), true)),
    }
}

// ---------------------------------------------------------------------------------------------
// MCP entries

fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost") || h == "::1" || h.starts_with("127.")
}

/// Validate an http(s) URL for a plugin MCP server.
pub fn valid_url(u: &str) -> Result<(), String> {
    if u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("url holds whitespace or control characters".into());
    }
    let (scheme, rest) = u
        .split_once("://")
        .ok_or_else(|| "url must be absolute".to_string())?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("url scheme must be http or https".into());
    }
    if rest.contains('#') {
        return Err("url must not hold a fragment".into());
    }
    let auth = rest.split(['/', '?']).next().unwrap_or("");
    if auth.contains('@') {
        return Err("url must not hold user information".into());
    }
    let (host, port) = if let Some(r) = auth.strip_prefix('[') {
        let (h, p) = r.split_once(']').ok_or("bad IPv6 host")?;
        (format!("[{h}]"), p.strip_prefix(':'))
    } else {
        match auth.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (auth.to_string(), None),
        }
    };
    if host.is_empty() {
        return Err("url has no host".into());
    }
    if !host.starts_with('[')
        && !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return Err("url has an invalid hostname".into());
    }
    if let Some(p) = port {
        if p.parse::<u16>().is_err() {
            return Err("url has an invalid port".into());
        }
    }
    if scheme == "http" && !is_loopback(&host) {
        return Err("plain http is only allowed for localhost".into());
    }
    Ok(())
}

fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c))
}

fn closed_fields(o: &Map<String, Value>, allowed: &[&str]) -> Result<(), String> {
    for k in o.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!("unknown field `{k}`"));
        }
    }
    Ok(())
}

/// Validate one `mcpServers` entry against the 1.0.0 rules.
pub fn validate_server(root_real: &Path, v: &Value) -> Result<ServerInfo, String> {
    let o = v.as_object().ok_or("server must be an object")?;
    let kind = o
        .get("type")
        .and_then(Value::as_str)
        .ok_or("missing type")?;
    match kind {
        "stdio" => {
            closed_fields(o, &["type", "command", "args", "env", "cwd"])?;
            let cmd = o
                .get("command")
                .and_then(Value::as_str)
                .ok_or("command must be a string")?;
            if cmd.is_empty() || cmd.chars().any(|c| c.is_control()) {
                return Err("command is empty or holds control characters".into());
            }
            if let Some(rel) = cmd.strip_prefix("./") {
                if rel.is_empty() || rel.split('/').any(|s| s == "..") {
                    return Err("command path escapes the plugin".into());
                }
                let p = root_real.join(rel);
                if !p.is_file() || !resolves_within(&p, root_real) {
                    return Err("command is not a file inside the plugin".into());
                }
            } else if cmd.contains(['/', '\\', ':']) {
                return Err("bare command must not hold a path separator or colon".into());
            }
            if let Some(a) = o.get("args") {
                if !a.as_array().is_some_and(|a| a.iter().all(Value::is_string)) {
                    return Err("args must be a list of strings".into());
                }
            }
            if let Some(e) = o.get("env") {
                let e = e
                    .as_object()
                    .filter(|e| e.values().all(Value::is_string))
                    .ok_or("env must be an object of strings")?;
                if e.keys().any(|k| k == "PLUGIN_ROOT" || k == "PLUGIN_DATA") {
                    return Err("env must not set PLUGIN_ROOT or PLUGIN_DATA".into());
                }
            }
            if let Some(c) = o.get("cwd") {
                let c = c.as_str().ok_or("cwd must be a string")?;
                let ok = c.starts_with("./")
                    || c.starts_with("${PLUGIN_ROOT}")
                    || c.starts_with("${PLUGIN_DATA}");
                if !ok || c.split('/').any(|s| s == "..") {
                    return Err("cwd must start with ./, ${PLUGIN_ROOT} or ${PLUGIN_DATA}".into());
                }
                if let Some(rel) = c.strip_prefix("./") {
                    let p = root_real.join(rel);
                    if p.exists() && !resolves_within(&p, root_real) {
                        return Err("cwd resolves outside the plugin".into());
                    }
                }
            }
            Ok(ServerInfo {
                name: String::new(),
                kind: "stdio".into(),
                command: Some(cmd.to_string()),
                url: None,
            })
        }
        "streamable-http" | "sse" => {
            closed_fields(o, &["type", "url", "headers"])?;
            let url = o
                .get("url")
                .and_then(Value::as_str)
                .ok_or("url must be a string")?;
            valid_url(url)?;
            if let Some(h) = o.get("headers") {
                let h = h
                    .as_object()
                    .filter(|h| h.values().all(Value::is_string))
                    .ok_or("headers must be an object of strings")?;
                let mut seen = std::collections::HashSet::new();
                for (k, v) in h {
                    if !is_token(k) {
                        return Err(format!("header name `{k}` is not a token"));
                    }
                    if v.as_str().unwrap_or("").chars().any(|c| c.is_control()) {
                        return Err("header value holds control characters".into());
                    }
                    if !seen.insert(k.to_ascii_lowercase()) {
                        return Err("header name repeats under different casing".into());
                    }
                }
            }
            Ok(ServerInfo {
                name: String::new(),
                kind: kind.into(),
                command: None,
                url: Some(url.to_string()),
            })
        }
        other => Err(format!("unknown server type `{other}`")),
    }
}

/// Parse a plugin's `mcp.json`. A document-level problem returns `Err` (MCP off); bad entries
/// become issues and are skipped.
pub fn load_mcp(
    root_real: &Path,
    path: &Path,
) -> Result<(Vec<ServerInfo>, Vec<Issue>), (String, bool)> {
    let text = read_bounded(path, MAX_JSON_BYTES)?;
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|_| ("mcp.json is not valid JSON".to_string(), false))?;
    let o = v
        .as_object()
        .ok_or(("mcp.json must hold an object".to_string(), false))?;
    if o.get("$schema").and_then(Value::as_str) != Some(MCP_SCHEMA) {
        return Err((
            "mcp.json has a missing or unsupported $schema".into(),
            false,
        ));
    }
    closed_fields(o, &["$schema", "mcpServers"]).map_err(|e| (format!("mcp.json: {e}"), false))?;
    let servers = match o.get("mcpServers") {
        None => return Ok((vec![], vec![])),
        Some(Value::Object(s)) => s,
        Some(_) => return Err(("mcpServers must be an object".into(), false)),
    };
    let (mut out, mut issues) = (vec![], vec![]);
    for (name, entry) in servers {
        match validate_server(root_real, entry) {
            Ok(mut s) => {
                s.name = name.clone();
                out.push(s);
            }
            Err(m) => issues.push(Issue {
                component: "mcp".into(),
                entry: name.clone(),
                message: m,
                failed: false,
            }),
        }
    }
    Ok((out, issues))
}

// ---------------------------------------------------------------------------------------------
// Skills

/// Scan `skills/` of a plugin: only immediate children holding a regular-file `SKILL.md`.
pub fn load_skills(root_real: &Path) -> Result<(Vec<SkillInfo>, Vec<Issue>), (String, bool)> {
    let dir = root_real.join("skills");
    if !dir.exists() {
        return Ok((vec![], vec![]));
    }
    if !dir.is_dir() || !resolves_within(&dir, root_real) {
        return Err(("skills is not a folder inside the plugin".into(), false));
    }
    let rd = std::fs::read_dir(&dir).map_err(|e| (format!("{:?}", e.kind()), true))?;
    let mut names: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| Some((e.file_name().to_str()?.to_string(), e.path())))
        .collect();
    names.sort();
    let (mut out, mut issues) = (vec![], vec![]);
    for (folder, p) in names {
        let md = p.join("SKILL.md");
        if !p.is_dir() || !md.is_file() {
            continue;
        }
        let mut issue = |m: String, failed: bool| {
            issues.push(Issue {
                component: "skills".into(),
                entry: folder.clone(),
                message: m,
                failed,
            })
        };
        if !resolves_within(&md, root_real) {
            issue("SKILL.md points outside the plugin".into(), false);
            continue;
        }
        let text = match read_bounded(&md, MAX_SKILL_BYTES) {
            Ok(t) => t,
            Err((m, failed)) => {
                issue(format!("SKILL.md: {m}"), failed);
                continue;
            }
        };
        let Some(fm) = frontmatter(&text) else {
            issue("SKILL.md has no frontmatter".into(), false);
            continue;
        };
        let name = fm.get("name").cloned().unwrap_or_default();
        if !valid_skill_name(&name) || name != folder {
            issue(
                "frontmatter name must be a valid skill name equal to the folder".into(),
                false,
            );
            continue;
        }
        let desc = fm.get("description").cloned().unwrap_or_default();
        if desc.is_empty() || desc.chars().count() > 1024 {
            issue("description must be 1-1024 characters".into(), false);
            continue;
        }
        out.push(SkillInfo {
            name,
            description: desc,
        });
    }
    Ok((out, issues))
}

// ---------------------------------------------------------------------------------------------
// Discovery

fn rec(name: &str, state: &str, reason: Option<String>, failed: bool) -> PluginRecord {
    PluginRecord {
        name: name.into(),
        state: state.into(),
        reason,
        failed,
        legacy_power: false,
        loaded: false,
        version: None,
        description: None,
        servers: vec![],
        skills: vec![],
        issues: vec![],
    }
}

/// Inspect one plugin root. Never panics; one plugin never hides another.
pub fn inspect_plugin(name: &str, root: &Path) -> PluginRecord {
    if !root.is_dir() {
        return rec(
            name,
            "invalid",
            Some("plugin folder is missing or unreadable".into()),
            false,
        );
    }
    let Ok(root_real) = root.canonicalize() else {
        return rec(
            name,
            "invalid",
            Some("plugin folder could not be read".into()),
            true,
        );
    };
    let manifest = root_real.join("plugin.json");
    if !manifest.exists() {
        let mut r = rec(name, "not-a-plugin", Some("no plugin.json".into()), false);
        if root_real.join("POWER.md").is_file() {
            r.legacy_power = true;
            r.reason = Some("legacy POWER.md power without plugin.json".into());
        }
        return r;
    }
    if !resolves_within(&manifest, &root_real) {
        return rec(
            name,
            "invalid",
            Some("plugin.json points outside the plugin folder".into()),
            false,
        );
    }
    let text = match read_bounded(&manifest, MAX_JSON_BYTES) {
        Ok(t) => t,
        Err((m, failed)) => {
            return rec(name, "invalid", Some(format!("plugin.json: {m}")), failed);
        }
    };
    let mut issues = vec![];
    let (version, description) = match parse_manifest(&text, &mut issues) {
        Ok(x) => x,
        Err(m) => return rec(name, "invalid", Some(m), false),
    };
    let mut r = rec(name, "off", None, false);
    r.version = version;
    r.description = description;
    match load_skills(&root_real) {
        Ok((s, i)) => {
            r.skills = s;
            issues.extend(i);
        }
        Err((m, failed)) => issues.push(Issue {
            component: "skills".into(),
            entry: String::new(),
            message: m,
            failed,
        }),
    }
    let mcp = root_real.join("mcp.json");
    if mcp.exists() {
        if !resolves_within(&mcp, &root_real) {
            issues.push(Issue {
                component: "mcp".into(),
                entry: String::new(),
                message: "mcp.json points outside the plugin folder".into(),
                failed: false,
            });
        } else {
            match load_mcp(&root_real, &mcp) {
                Ok((s, i)) => {
                    r.servers = s;
                    issues.extend(i);
                }
                Err((m, failed)) => issues.push(Issue {
                    component: "mcp".into(),
                    entry: String::new(),
                    message: m,
                    failed,
                }),
            }
        }
    }
    r.issues = issues;
    r
}

/// Validate a manifest document; returns `(version, description)`. Unknown fields become issues.
fn parse_manifest(
    text: &str,
    issues: &mut Vec<Issue>,
) -> Result<(Option<String>, Option<String>), String> {
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|_| "plugin.json is not valid JSON".to_string())?;
    let o = v.as_object().ok_or("plugin.json must hold a JSON object")?;
    match o.get("$schema").and_then(Value::as_str) {
        None | Some("") => return Err("plugin.json is missing $schema".into()),
        Some(s) if s == MANIFEST_SCHEMA => {}
        Some(s) if s.starts_with(SCHEMA_PREFIX) => {
            return Err(format!("unsupported Agent Plugins version: {s}"))
        }
        Some(s) => return Err(format!("$schema is not an Agent Plugins schema: {s}")),
    }
    let name = o.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        return Err("plugin.json is missing name".into());
    }
    if !valid_plugin_name(name) {
        return Err(
            "name must be 1-64 lowercase letters, digits, hyphens or periods, start and end \
             with a letter or digit, and not repeat - or ."
                .into(),
        );
    }
    for k in STRING_FIELDS {
        if o.get(*k).is_some_and(|x| !x.is_string()) {
            return Err(format!("{k} must be a string"));
        }
    }
    if let Some(a) = o.get("author") {
        let ao = a.as_object().ok_or("author must be an object")?;
        for (k, x) in ao {
            if !matches!(k.as_str(), "name" | "email" | "url") || !x.is_string() {
                return Err("author may only hold string name, email and url".into());
            }
        }
    }
    if let Some(k) = o.get("keywords") {
        if !k.as_array().is_some_and(|a| a.iter().all(Value::is_string)) {
            return Err("keywords must be a list of strings".into());
        }
    }
    for k in o.keys() {
        if !ALLOWED_FIELDS.contains(&k.as_str()) {
            issues.push(Issue {
                component: "manifest".into(),
                entry: k.clone(),
                message: "unknown top-level field ignored".into(),
                failed: false,
            });
        }
    }
    if o.get("extensions").is_some_and(|e| !e.is_object()) {
        issues.push(Issue {
            component: "manifest".into(),
            entry: "extensions".into(),
            message: "extensions must be an object; ignored".into(),
            failed: false,
        });
    }
    let s = |k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
    Ok((s("version"), s("description")))
}

/// Discover plugins under a powers home.
pub fn discover_in(home: &Path) -> Discovery {
    let index = home.join("installed.json");
    let mut names: Vec<String> = vec![];
    let mut index_error = None;
    if index.exists() {
        match read_bounded(&index, MAX_INDEX_BYTES) {
            Err((m, true)) => index_error = Some(format!("installed.json could not be read: {m}")),
            Err(_) => {}
            Ok(t) => {
                if let Ok(v) = serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')) {
                    if let Some(a) = v.get("installedPowers").and_then(Value::as_array) {
                        for p in a {
                            if let Some(n) = p.get("name").and_then(Value::as_str) {
                                if plain_segment(n) {
                                    names.push(n.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    names.sort();
    names.dedup();
    let plugins = names
        .iter()
        .map(|n| inspect_plugin(n, &home.join("installed").join(n)))
        .collect();
    Discovery {
        plugins,
        index_error,
    }
}

pub fn discover() -> Discovery {
    discover_in(&powers_home())
}

/// JSON shape of `plugins list --json`.
pub fn to_json(d: &Discovery) -> Value {
    json!({"plugins": d.plugins, "index_error": d.index_error})
}

/// Human-readable listing.
pub fn render(d: &Discovery) -> String {
    let mut s = String::new();
    if let Some(e) = &d.index_error {
        s.push_str(&format!("error: {e}\n"));
    }
    if d.plugins.is_empty() && d.index_error.is_none() {
        s.push_str("no plugins installed (looked in installed.json under the powers home)\n");
    }
    for p in &d.plugins {
        let v = p.version.as_deref().unwrap_or("-");
        s.push_str(&format!("{}\t{}\t{}", p.name, p.state, v));
        if let Some(r) = &p.reason {
            s.push_str(&format!("\t{r}"));
        } else if let Some(d) = &p.description {
            s.push_str(&format!("\t{d}"));
        }
        s.push('\n');
        for k in &p.skills {
            s.push_str(&format!("  skill  {}\n", k.name));
        }
        for m in &p.servers {
            let t = m.command.as_deref().or(m.url.as_deref()).unwrap_or("");
            s.push_str(&format!("  mcp    {} ({}) {t}\n", m.name, m.kind));
        }
        for i in &p.issues {
            s.push_str(&format!(
                "  issue  [{}] {}: {}\n",
                i.component, i.entry, i.message
            ));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn w(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }
    fn manifest(name: &str) -> String {
        format!(
            r#"{{"$schema":"{MANIFEST_SCHEMA}","name":"{name}","version":"1.0.0","description":"d"}}"#
        )
    }
    fn skill(name: &str) -> String {
        format!("---\nname: {name}\ndescription: does {name}\n---\nbody\n")
    }

    #[test]
    fn names() {
        assert!(valid_plugin_name("a.b-c1"));
        assert!(!valid_plugin_name("A"));
        assert!(!valid_plugin_name("a--b"));
        assert!(!valid_plugin_name("-a"));
        assert!(valid_skill_name("my-skill"));
        assert!(!valid_skill_name("my.skill"));
        assert!(!plain_segment("a/b"));
        assert!(!plain_segment("c:x"));
        assert!(!plain_segment(".."));
    }

    #[test]
    fn urls() {
        assert!(valid_url("https://example.com/mcp").is_ok());
        assert!(valid_url("http://127.0.0.1:8080/x").is_ok());
        assert!(valid_url("http://example.com").is_err());
        assert!(valid_url("https://u:p@example.com").is_err());
        assert!(valid_url("https://example.com/#f").is_err());
        assert!(valid_url("https://example.com:99999").is_err());
        assert!(valid_url("ftp://x").is_err());
    }

    #[test]
    fn discovery_states_and_isolation() {
        let t = tempfile::tempdir().unwrap();
        let h = t.path();
        w(
            &h.join("installed.json"),
            r#"{"installedPowers":[{"name":"good"},{"name":"legacy"},{"name":"bad"},{"name":"missing"},{"name":"../evil"},{"name":"x:y"}]}"#,
        );
        let g = h.join("installed/good");
        w(&g.join("plugin.json"), &manifest("good"));
        w(&g.join("skills/alpha/SKILL.md"), &skill("alpha"));
        w(&g.join("skills/wrong/SKILL.md"), &skill("other"));
        w(
            &g.join("mcp.json"),
            &format!(
                r#"{{"$schema":"{MCP_SCHEMA}","mcpServers":{{
                "a":{{"type":"stdio","command":"node","args":["x"]}},
                "b":{{"type":"http","url":"https://e.com"}},
                "c":{{"type":"sse","url":"https://e.com/sse"}},
                "d":{{"type":"stdio","command":"/abs/bin"}}}}}}"#
            ),
        );
        w(&h.join("installed/legacy/POWER.md"), "# power");
        w(&h.join("installed/bad/plugin.json"), "{not json");
        let d = discover_in(h);
        assert!(d.index_error.is_none());
        let by = |n: &str| d.plugins.iter().find(|p| p.name == n).unwrap();
        assert_eq!(d.plugins.len(), 4);
        let good = by("good");
        assert_eq!(good.state, "off");
        assert!(!good.loaded);
        assert_eq!(good.skills.len(), 1);
        assert_eq!(good.servers.len(), 2);
        assert_eq!(good.issues.len(), 3, "{:?}", good.issues);
        assert_eq!(by("legacy").state, "not-a-plugin");
        assert!(by("legacy").legacy_power);
        assert_eq!(by("bad").state, "invalid");
        assert_eq!(by("missing").state, "invalid");
        let out = render(&d);
        assert!(out.contains("good\toff"));
        assert!(to_json(&d)["plugins"].as_array().unwrap().len() == 4);
    }

    #[test]
    fn manifest_rules() {
        let t = tempfile::tempdir().unwrap();
        for (body, expect) in [
            (r#"{"name":"a"}"#, "missing $schema"),
            (
                r#"{"$schema":"https://agent-plugins.org/schemas/9.9.9/plugin.schema.json","name":"a"}"#,
                "unsupported",
            ),
            (
                r#"{"$schema":"https://x.test/s","name":"a"}"#,
                "not an Agent Plugins",
            ),
            (
                &format!(r#"{{"$schema":"{MANIFEST_SCHEMA}","name":"Bad"}}"#),
                "name must be",
            ),
            (
                &format!(r#"{{"$schema":"{MANIFEST_SCHEMA}","name":"a","author":{{"x":"y"}}}}"#),
                "author",
            ),
        ] {
            let p = t.path().join("p");
            let _ = fs::remove_dir_all(&p);
            w(&p.join("plugin.json"), body);
            let r = inspect_plugin("p", &p);
            assert_eq!(r.state, "invalid", "{body}");
            assert!(r.reason.unwrap().contains(expect), "{body}");
        }
        let p = t.path().join("q");
        w(
            &p.join("plugin.json"),
            &format!(r#"{{"$schema":"{MANIFEST_SCHEMA}","name":"q","weird":1}}"#),
        );
        let r = inspect_plugin("q", &p);
        assert_eq!(r.state, "off");
        assert_eq!(r.issues.len(), 1);
    }

    #[test]
    fn bad_mcp_document_turns_mcp_off_only() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("p");
        w(&p.join("plugin.json"), &manifest("p"));
        w(&p.join("skills/s/SKILL.md"), &skill("s"));
        w(&p.join("mcp.json"), r#"{"mcpServers":{}}"#);
        let r = inspect_plugin("p", &p);
        assert_eq!(r.state, "off");
        assert_eq!(r.skills.len(), 1);
        assert!(r.servers.is_empty());
        assert_eq!(r.issues.len(), 1);
    }

    #[test]
    fn relative_command_must_be_inside_and_real() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        w(&root.join("bin/run"), "#!/bin/sh");
        let ok = json!({"type":"stdio","command":"./bin/run"});
        assert!(validate_server(&root, &ok).is_ok());
        let missing = json!({"type":"stdio","command":"./bin/none"});
        assert!(validate_server(&root, &missing).is_err());
        let up = json!({"type":"stdio","command":"./../x"});
        assert!(validate_server(&root, &up).is_err());
        let env = json!({"type":"stdio","command":"x","env":{"PLUGIN_ROOT":"1"}});
        assert!(validate_server(&root, &env).is_err());
        let hdr = json!({"type":"sse","url":"https://e.com","headers":{"A":"1","a":"2"}});
        assert!(validate_server(&root, &hdr).is_err());
        let extra = json!({"type":"stdio","command":"x","bogus":1});
        assert!(validate_server(&root, &extra).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let outside = t.path().join("outside");
        w(&outside.join("SKILL.md"), &skill("evil"));
        let p = t.path().join("p");
        w(&p.join("plugin.json"), &manifest("p"));
        fs::create_dir_all(p.join("skills")).unwrap();
        std::os::unix::fs::symlink(&outside, p.join("skills/evil")).unwrap();
        let r = inspect_plugin("p", &p);
        assert!(r.skills.is_empty());
        assert_eq!(r.issues.len(), 1);
    }

    #[test]
    fn malformed_index_lists_nothing() {
        let t = tempfile::tempdir().unwrap();
        w(&t.path().join("installed.json"), "garbage");
        let d = discover_in(t.path());
        assert!(d.plugins.is_empty());
        assert!(d.index_error.is_none());
        let d = discover_in(&t.path().join("nope"));
        assert!(d.plugins.is_empty());
    }

    #[test]
    fn frontmatter_folded() {
        let f = frontmatter("---\nname: a\ndescription: >\n  one\n  two\n---\nx").unwrap();
        assert_eq!(f["description"], "one two");
        assert!(frontmatter("no fm").is_none());
        assert!(frontmatter("---\nname: a\n").is_none());
    }
}
