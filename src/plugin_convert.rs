//! `plugins convert <src> <dest>`: turn a Claude Code, Codex or Cursor plugin package into a
//! standard Agent Plugins package (agent-plugins.org 1.0.0) at a new folder. Nothing is executed
//! and the source is never written. The output is built in a hidden staging folder next to `dest`,
//! checked with the same loader `plugins list` uses, and moved into place only when valid.
use crate::plugin_import::{copy_tree, Budget};
use crate::plugins::{self, MANIFEST_SCHEMA, MCP_SCHEMA};
use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const CANDIDATES: &[&str] = &[
    ".claude-plugin/plugin.json",
    ".codex-plugin/plugin.json",
    ".cursor-plugin/plugin.json",
    ".plugin/plugin.json",
    ".github/plugin/plugin.json",
];
const KEEP_STRINGS: &[&str] = &[
    "version",
    "description",
    "homepage",
    "repository",
    "license",
];

#[derive(Debug, Default, Serialize)]
pub struct ConvertReport {
    pub name: String,
    pub source_manifest: String,
    pub dest: String,
    pub skills: Vec<String>,
    pub servers: Vec<String>,
    pub skipped_servers: Vec<String>,
    pub not_converted: Vec<String>,
    pub notes: Vec<String>,
}

fn is_link(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
}

fn read_json(p: &Path) -> Result<Value> {
    let md = std::fs::metadata(p)?;
    if md.len() > 4 * 1024 * 1024 {
        bail!("{} is over 4 MiB", p.display());
    }
    let t = std::fs::read_to_string(p)?;
    Ok(serde_json::from_str(t.trim_start_matches('\u{feff}'))?)
}

fn normalize_name(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        let c = if c.is_ascii_alphanumeric() || c == '.' {
            c
        } else {
            '-'
        };
        if (c == '-' || c == '.') && (out.is_empty() || out.ends_with(['-', '.'])) {
            continue;
        }
        out.push(c);
    }
    out.trim_end_matches(['-', '.']).chars().take(64).collect()
}

/// A `./`-relative declared path resolved inside the package, never through a link.
fn declared(root: &Path, raw: &str) -> Option<PathBuf> {
    let rel = raw.strip_prefix("./").unwrap_or(raw);
    if raw.starts_with('/') || raw.contains('\\') || rel.split('/').any(|s| s == "..") {
        return None;
    }
    let mut cur = root.to_path_buf();
    for seg in rel.split('/').filter(|s| !s.is_empty() && *s != ".") {
        cur.push(seg);
        if is_link(&cur) {
            return None;
        }
    }
    let r = cur.canonicalize().ok()?;
    r.starts_with(root).then_some(r)
}

fn find_source_manifest(src: &Path) -> Result<(PathBuf, String)> {
    for c in CANDIDATES {
        let p = src.join(c);
        if p.is_file() && !is_link(&p) && p.parent().is_some_and(|d| !is_link(d)) {
            return Ok((p, (*c).into()));
        }
    }
    let top = src.join("plugin.json");
    if top.is_file() && !is_link(&top) {
        let v = read_json(&top)?;
        let schema = v.get("$schema").and_then(Value::as_str).unwrap_or("");
        if schema.starts_with(plugins::SCHEMA_PREFIX) {
            bail!("already_standard: the package already carries an Agent Plugins plugin.json");
        }
        return Ok((top, "plugin.json".into()));
    }
    bail!("manifest_not_found: no client plugin manifest found")
}

fn skill_name_of(dir: &Path) -> String {
    let folder = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Ok(t) = std::fs::read_to_string(dir.join("SKILL.md")) else {
        return folder;
    };
    match plugins::frontmatter(&t).and_then(|m| m.get("name").cloned()) {
        Some(n) if plugins::valid_skill_name(&n) => n,
        _ => folder,
    }
}

fn collect_skill_dirs(
    root: &Path,
    manifest: &Map<String, Value>,
    notes: &mut Vec<String>,
) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = vec![];
    match manifest.get("skills") {
        Some(Value::String(s)) => roots.extend(declared(root, s)),
        Some(Value::Array(a)) => {
            for s in a.iter().filter_map(Value::as_str) {
                match declared(root, s) {
                    Some(p) => roots.push(p),
                    None => notes.push(format!(
                        "skills path `{s}` is not inside the package; ignored"
                    )),
                }
            }
        }
        _ => {}
    }
    if roots.is_empty() {
        for d in ["skills", ".claude/skills", ".agents/skills"] {
            if let Some(p) = declared(root, d) {
                if p.is_dir() {
                    roots.push(p);
                }
            }
        }
    }
    let mut out = vec![];
    for r in roots {
        if r.join("SKILL.md").is_file() {
            out.push(r);
            continue;
        }
        let mut kids: Vec<PathBuf> = std::fs::read_dir(&r)
            .map(|rd| rd.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        kids.sort();
        let before = out.len();
        for k in kids {
            if k.is_dir()
                && !is_link(&k)
                && k.join("SKILL.md").is_file()
                && !is_link(&k.join("SKILL.md"))
            {
                out.push(k);
            }
        }
        if out.len() == before {
            notes.push(format!(
                "declared skills path {} held no skill",
                r.display()
            ));
        }
    }
    out
}

fn bundled_rel(root: &Path, s: &str) -> Option<String> {
    let rel = s
        .strip_prefix("${PLUGIN_ROOT}/")
        .or_else(|| s.strip_prefix("./"))
        .unwrap_or(s);
    (!rel.is_empty() && root.join(rel).exists()).then(|| format!("./{rel}"))
}

fn convert_server(root: &Path, spec: &Value) -> Result<Value, String> {
    let o = spec.as_object().ok_or("server is not an object")?;
    let text = spec
        .to_string()
        .replace("${CLAUDE_PLUGIN_ROOT}", "${PLUGIN_ROOT}")
        .replace("${CODEX_PLUGIN_ROOT}", "${PLUGIN_ROOT}");
    let spec: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let o2 = spec.as_object().unwrap_or(o);
    // any placeholder besides the two the standard defines
    let mut scan = text.as_str();
    while let Some(i) = scan.find("${") {
        let rest = &scan[i + 2..];
        let Some(end) = rest.find('}') else {
            return Err("unterminated ${".into());
        };
        let var = &rest[..end];
        if var != "PLUGIN_ROOT" && var != "PLUGIN_DATA" {
            return Err(format!("needs ${{{var}}}"));
        }
        scan = &rest[end + 1..];
    }
    let mut out = Map::new();
    if let Some(cmd) = o2.get("command").and_then(Value::as_str) {
        out.insert("type".into(), json!("stdio"));
        let c = if cmd.contains('/') && !cmd.starts_with('/') {
            bundled_rel(root, cmd).ok_or("command is not a file in the package")?
        } else if cmd.starts_with('/') || cmd.contains(['\\', ':']) {
            return Err("absolute command".into());
        } else {
            cmd.to_string()
        };
        out.insert("command".into(), json!(c));
        if let Some(a) = o2.get("args") {
            out.insert("args".into(), a.clone());
        }
        if let Some(e) = o2.get("env") {
            out.insert("env".into(), e.clone());
        }
        if let Some(cw) = o2.get("cwd").and_then(Value::as_str) {
            if cw.starts_with('/') {
                return Err("absolute cwd".into());
            }
            if cw.starts_with("${PLUGIN_ROOT}") || cw.starts_with("${PLUGIN_DATA}") {
                out.insert("cwd".into(), json!(cw));
            } else {
                out.insert(
                    "cwd".into(),
                    json!(bundled_rel(root, cw).ok_or("cwd is not in the package")?),
                );
            }
        }
    } else if let Some(url) = o2.get("url").and_then(Value::as_str) {
        let t = match o2.get("type").and_then(Value::as_str) {
            None | Some("http") | Some("streamable-http") => "streamable-http",
            Some("sse") => "sse",
            Some(other) => return Err(format!("unknown transport `{other}`")),
        };
        out.insert("type".into(), json!(t));
        out.insert("url".into(), json!(url));
        if let Some(h) = o2.get("headers") {
            out.insert("headers".into(), h.clone());
        }
    } else {
        return Err("no command or url".into());
    }
    let v = Value::Object(out);
    let real = root.canonicalize().map_err(|e| e.to_string())?;
    plugins::validate_server(&real, &v)?;
    Ok(v)
}

fn collect_servers(
    root: &Path,
    manifest: &Map<String, Value>,
    notes: &mut Vec<String>,
) -> Map<String, Value> {
    let mut raw: Option<Value> = None;
    match manifest.get("mcpServers") {
        Some(Value::Object(o)) => raw = Some(Value::Object(o.clone())),
        Some(Value::String(s)) => match declared(root, s).map(|p| read_json(&p)) {
            Some(Ok(v)) => raw = Some(v),
            _ => notes.push(format!("mcpServers file `{s}` could not be read")),
        },
        _ => {}
    }
    if raw.is_none() {
        for f in [".mcp.json", "mcp.json"] {
            if let Some(p) = declared(root, f) {
                if let Ok(v) = read_json(&p) {
                    raw = Some(v);
                    break;
                }
            }
        }
    }
    let Some(Value::Object(o)) = raw else {
        return Map::new();
    };
    match o.get("mcpServers") {
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            notes.push("mcpServers is not an object; no servers converted".into());
            Map::new()
        }
        None if o.values().all(Value::is_object) => o,
        None => {
            notes.push("MCP file has an unrecognised shape; no servers converted".into());
            Map::new()
        }
    }
}

pub fn convert_plugin(src: &Path, dest: &Path) -> Result<ConvertReport> {
    if is_link(src) || !src.is_dir() {
        bail!("source_not_a_directory: {}", src.display());
    }
    let src_real = src.canonicalize()?;
    if dest.exists() || is_link(dest) {
        bail!("dest_exists: {} already exists", dest.display());
    }
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let dest_abs = parent
        .canonicalize()?
        .join(dest.file_name().unwrap_or_default());
    if dest_abs.starts_with(&src_real) {
        bail!(
            "dest_inside_source: {} is inside the source",
            dest.display()
        );
    }
    let (mpath, mrel) = find_source_manifest(&src_real)?;
    let mv = read_json(&mpath)?;
    let m = mv
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("manifest must hold a JSON object"))?;
    let name = normalize_name(m.get("name").and_then(Value::as_str).unwrap_or(""));
    if !plugins::valid_plugin_name(&name) {
        bail!("invalid_name: no valid plugin name can be derived from the manifest");
    }
    let mut rep = ConvertReport {
        name: name.clone(),
        source_manifest: mrel,
        dest: dest_abs.display().to_string(),
        ..Default::default()
    };

    let stage = parent.join(format!(".{}.convert-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    let result = build(&src_real, m, &name, &stage, &mut rep);
    match result {
        Ok(()) => {
            if let Err(e) = std::fs::rename(&stage, &dest_abs) {
                let _ = std::fs::remove_dir_all(&stage);
                bail!("could not move the converted plugin into place: {e}");
            }
            Ok(rep)
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&stage);
            Err(e)
        }
    }
}

fn build(
    src: &Path,
    m: &Map<String, Value>,
    name: &str,
    stage: &Path,
    rep: &mut ConvertReport,
) -> Result<()> {
    let mut budget = Budget::default();
    copy_tree(src, stage, &mut budget)?;
    rep.notes.extend(budget.skipped.iter().cloned());

    // skills
    let dirs = collect_skill_dirs(src, m, &mut rep.notes);
    let skills_root = stage.join("skills");
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut placed: Vec<(PathBuf, String)> = vec![];
    for d in &dirs {
        let n = skill_name_of(d);
        if !taken.insert(n.to_lowercase()) {
            rep.notes
                .push(format!("skill `{n}` duplicates an earlier one; left out"));
            continue;
        }
        placed.push((d.clone(), n));
    }
    // clear old skills entries that a placed skill replaces or renames
    for (d, n) in &placed {
        if d.parent() == Some(&src.join("skills")) {
            if let Some(f) = d.file_name() {
                let _ = std::fs::remove_dir_all(skills_root.join(f));
            }
        }
        let t = skills_root.join(n);
        if t.exists() {
            let _ = std::fs::remove_dir_all(&t);
            rep.notes.push(format!("existing skills/{n} replaced"));
        }
    }
    for (d, n) in &placed {
        let mut b = Budget::default();
        copy_tree(d, &skills_root.join(n), &mut b)?;
        rep.skills.push(n.clone());
    }

    // mcp
    let _ = std::fs::remove_file(stage.join("mcp.json"));
    let mut out = Map::new();
    for (sn, spec) in collect_servers(src, m, &mut rep.notes) {
        match convert_server(stage, &spec) {
            Ok(v) => {
                rep.servers.push(sn.clone());
                out.insert(sn, v);
            }
            Err(why) => rep.skipped_servers.push(format!("{sn}: {why}")),
        }
    }
    if !out.is_empty() {
        let doc = json!({"$schema": MCP_SCHEMA, "mcpServers": Value::Object(out)});
        std::fs::write(
            stage.join("mcp.json"),
            serde_json::to_string_pretty(&doc)? + "\n",
        )?;
    }

    // manifest
    let mut man = Map::new();
    man.insert("$schema".into(), json!(MANIFEST_SCHEMA));
    man.insert("name".into(), json!(name));
    for k in KEEP_STRINGS {
        if let Some(s) = m.get(*k).and_then(Value::as_str) {
            man.insert((*k).into(), json!(s));
        }
    }
    match m.get("author") {
        Some(Value::String(s)) => {
            man.insert("author".into(), json!({"name": s}));
        }
        Some(Value::Object(a)) => {
            let mut o = Map::new();
            for k in ["name", "email", "url"] {
                if let Some(s) = a.get(k).and_then(Value::as_str) {
                    o.insert(k.into(), json!(s));
                }
            }
            man.insert("author".into(), Value::Object(o));
        }
        _ => {}
    }
    if let Some(k) = m.get("keywords").and_then(Value::as_array) {
        let ks: Vec<&str> = k.iter().filter_map(Value::as_str).collect();
        man.insert("keywords".into(), json!(ks));
    }
    for k in m.keys() {
        if k != "name" && k != "author" && k != "keywords" && !KEEP_STRINGS.contains(&k.as_str()) {
            rep.not_converted.push(k.clone());
        }
    }
    let tmp_manifest = stage.join("plugin.json");
    // a client root plugin.json is replaced by the generated one
    std::fs::write(
        &tmp_manifest,
        serde_json::to_string_pretty(&Value::Object(man))? + "\n",
    )?;

    let rec = plugins::inspect_plugin(name, stage);
    if rec.state != "off" {
        bail!(
            "converted plugin failed validation: {}",
            rec.reason.unwrap_or_else(|| rec.state.clone())
        );
    }
    Ok(())
}

pub fn render(r: &ConvertReport) -> String {
    let mut s = format!(
        "converted `{}` from {} -> {}\n  skills: {}\n  servers: {}\n",
        r.name,
        r.source_manifest,
        r.dest,
        if r.skills.is_empty() {
            "-".into()
        } else {
            r.skills.join(", ")
        },
        if r.servers.is_empty() {
            "-".into()
        } else {
            r.servers.join(", ")
        },
    );
    for x in &r.skipped_servers {
        s += &format!("  skipped server {x}\n");
    }
    if !r.not_converted.is_empty() {
        s += &format!("  not converted: {}\n", r.not_converted.join(", "));
    }
    for n in &r.notes {
        s += &format!("  note: {n}\n");
    }
    s
}

pub fn run_cli(src: &Path, dest: &Path, json_out: bool) -> Result<()> {
    let r = convert_plugin(src, dest)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&r)?);
    } else {
        print!("{}", render(&r));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }
    fn skill(n: &str) -> String {
        format!("---\nname: {n}\ndescription: d\n---\nbody")
    }

    #[test]
    fn converts_claude_package() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path().join("src");
        w(
            &s.join(".claude-plugin/plugin.json"),
            r#"{"name":"My Plugin","version":"1.0.0","author":"Ann","keywords":["a"],"commands":"./c"}"#,
        );
        w(&s.join("skills/foo/SKILL.md"), &skill("renamed"));
        w(&s.join("bin/srv"), "#!/bin/sh\n");
        w(
            &s.join(".mcp.json"),
            r#"{"mcpServers":{
              "ok":{"command":"${CLAUDE_PLUGIN_ROOT}/bin/srv"},
              "web":{"type":"http","url":"https://example.com/mcp"},
              "abs":{"command":"/usr/bin/x"},
              "env":{"command":"x","args":["${HOME}"]}}}"#,
        );
        let d = t.path().join("out/dest");
        let r = convert_plugin(&s, &d).unwrap();
        assert_eq!(r.name, "my-plugin");
        assert_eq!(r.skills, vec!["renamed"]);
        assert!(d.join("skills/renamed/SKILL.md").is_file());
        assert!(!d.join("skills/foo").exists());
        assert_eq!(r.servers, vec!["ok", "web"], "{:?}", r.skipped_servers);
        assert_eq!(r.skipped_servers.len(), 2);
        assert_eq!(r.not_converted, vec!["commands"]);
        let rec = plugins::inspect_plugin("my-plugin", &d);
        assert_eq!(rec.state, "off");
        assert_eq!(rec.servers.len(), 2);
        // source untouched
        assert!(!s.join("plugin.json").exists());
        // no staging left
        let left: Vec<_> = std::fs::read_dir(t.path().join("out"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(left.len(), 1);
    }

    #[test]
    fn refuses_standard_existing_dest_and_inside() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path().join("src");
        w(
            &s.join("plugin.json"),
            &format!(r#"{{"$schema":"{MANIFEST_SCHEMA}","name":"x"}}"#),
        );
        let e = convert_plugin(&s, &t.path().join("d"))
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("already_standard"), "{e}");
        w(&s.join(".codex-plugin/plugin.json"), r#"{"name":"x"}"#);
        std::fs::create_dir_all(t.path().join("d")).unwrap();
        assert!(convert_plugin(&s, &t.path().join("d"))
            .unwrap_err()
            .to_string()
            .starts_with("dest_exists"));
        assert!(convert_plugin(&s, &s.join("inner"))
            .unwrap_err()
            .to_string()
            .starts_with("dest_inside_source"));
        assert!(!t.path().join("d/plugin.json").exists());
    }

    #[test]
    fn invalid_name_leaves_nothing() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path().join("src");
        w(&s.join(".cursor-plugin/plugin.json"), r#"{"name":"!!!"}"#);
        let d = t.path().join("d");
        assert!(convert_plugin(&s, &d).is_err());
        assert!(!d.exists());
    }

    #[test]
    fn root_skill_dir_and_duplicates() {
        let t = tempfile::tempdir().unwrap();
        let s = t.path().join("src");
        w(
            &s.join(".codex-plugin/plugin.json"),
            r#"{"name":"p","skills":["./a","./b"]}"#,
        );
        w(&s.join("a/SKILL.md"), &skill("same"));
        w(&s.join("b/SKILL.md"), &skill("same"));
        let r = convert_plugin(&s, &t.path().join("d")).unwrap();
        assert_eq!(r.skills, vec!["same"]);
        assert!(r.notes.iter().any(|n| n.contains("duplicates")));
    }
}
