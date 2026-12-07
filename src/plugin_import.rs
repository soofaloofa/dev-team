//! Safe conversion of a foreign plugin package (Codex / Claude Code / Cursor vendor directories or
//! an Agent Plugins `plugin.json`) into dev-team skills plus disabled `mcp.json` entries.
//!
//! Nothing in the package is executed: conversion reads JSON and copies bytes. Declared paths must
//! be `./`-relative, free of `..`, and resolve inside the package; links inside copied trees are
//! skipped and reported. MCP servers whose program lives in the package are refused (they cannot
//! start once the package root is gone). Imported servers are written `disabled: true`.
//!
//! Also hosts the shared install helpers (bounded tree copy, conflict strategies, `mcp.json` merge)
//! used by `onboarding_import`.
use crate::plugins::{frontmatter, valid_skill_name};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};

pub const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_SKILLS: usize = 200;
pub const MAX_DEPTH: usize = 8;
pub const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_TREE_FILES: usize = 2000;
pub const MAX_TREE_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_DIR_ENTRIES: usize = 5000;
pub const MAX_SKILL_DIRS: usize = 5000;
pub const MAX_SERVERS: usize = 100;
pub const MAX_SKIP_NOTES: usize = 50;

/// A refusal with a stable code.
#[derive(Debug)]
pub struct ImportError {
    pub code: &'static str,
    pub message: String,
}
impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for ImportError {}
fn refuse<T>(code: &'static str, message: impl Into<String>) -> Result<T> {
    Err(ImportError {
        code,
        message: message.into(),
    }
    .into())
}

/// Strip control characters so package-supplied text cannot repaint the terminal.
pub fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .chars()
        .take(300)
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Conflict strategies and outcomes

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Conflict {
    #[default]
    Skip,
    Rename,
    Overwrite,
}
impl std::str::FromStr for Conflict {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "skip" => Ok(Self::Skip),
            "rename" => Ok(Self::Rename),
            "overwrite" => Ok(Self::Overwrite),
            o => Err(format!(
                "unknown conflict strategy `{o}` (skip|rename|overwrite)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "name", rename_all = "snake_case")]
pub enum Outcome {
    /// Newly written under this final name.
    Imported(String),
    /// Written under a different name because of a conflict.
    Renamed(String),
    /// Replaced an existing item (the old one was backed up).
    Overwritten(String),
    /// Identical item already present.
    Existing(String),
    /// A different item exists and the strategy was `skip`.
    Conflict(String),
}
impl Outcome {
    pub fn label(&self) -> &'static str {
        match self {
            Outcome::Imported(_) => "imported",
            Outcome::Renamed(_) => "renamed",
            Outcome::Overwritten(_) => "overwritten",
            Outcome::Existing(_) => "existing",
            Outcome::Conflict(_) => "conflict",
        }
    }
    pub fn name(&self) -> &str {
        match self {
            Outcome::Imported(n)
            | Outcome::Renamed(n)
            | Outcome::Overwritten(n)
            | Outcome::Existing(n)
            | Outcome::Conflict(n) => n,
        }
    }
    pub fn wrote(&self) -> bool {
        matches!(
            self,
            Outcome::Imported(_) | Outcome::Renamed(_) | Outcome::Overwritten(_)
        )
    }
}

fn short_hash(s: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(s.as_bytes()))[..8].to_string()
}

// ---------------------------------------------------------------------------------------------
// Bounded tree copy

#[derive(Debug, Default)]
pub struct Budget {
    pub files: usize,
    pub bytes: u64,
    pub skipped: Vec<String>,
    pub skipped_overflow: usize,
}
impl Budget {
    fn skip(&mut self, note: String) {
        if self.skipped.len() < MAX_SKIP_NOTES {
            self.skipped.push(note);
        } else {
            self.skipped_overflow += 1;
        }
    }
}

/// Copy a directory tree: regular files and directories only (links skipped and noted), bounded
/// by per-file, per-tree file count and byte ceilings. The allowance is spent only on copies that
/// landed.
pub fn copy_tree(src: &Path, dst: &Path, b: &mut Budget) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    let mut rd: Vec<_> = std::fs::read_dir(src)?
        .flatten()
        .take(MAX_DIR_ENTRIES)
        .collect();
    rd.sort_by_key(|e| e.file_name());
    for e in rd {
        let p = e.path();
        let name = e.file_name();
        let md = std::fs::symlink_metadata(&p)?;
        let ft = md.file_type();
        if ft.is_symlink() {
            b.skip(format!("link skipped: {}", one_line(&p.to_string_lossy())));
        } else if ft.is_dir() {
            if name == ".git" || name == "node_modules" {
                continue;
            }
            copy_tree(&p, &dst.join(&name), b)?;
        } else if ft.is_file() {
            if md.len() > MAX_FILE_BYTES {
                b.skip(format!(
                    "file over {MAX_FILE_BYTES} bytes skipped: {}",
                    one_line(&p.to_string_lossy())
                ));
            } else if b.files >= MAX_TREE_FILES || b.bytes + md.len() > MAX_TREE_BYTES {
                b.skip(format!(
                    "tree ceiling reached; skipped {}",
                    one_line(&p.to_string_lossy())
                ));
            } else {
                std::fs::copy(&p, dst.join(&name))?;
                b.files += 1;
                b.bytes += md.len();
            }
        }
    }
    Ok(())
}

fn list_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for e in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if e.file_type().is_file() {
            if let Ok(rel) = e.path().strip_prefix(root) {
                out.insert(
                    rel.to_path_buf(),
                    std::fs::read(e.path()).unwrap_or_default(),
                );
            }
        }
    }
    out
}

/// Per-file byte comparison of two trees (the source's copyable files vs the destination).
pub fn trees_equal(src: &Path, dst: &Path) -> bool {
    let (a, b) = (list_files(src), list_files(dst));
    a.iter().all(|(k, v)| b.get(k) == Some(v))
}

fn backup_dir(root: &Path) -> PathBuf {
    root.parent()
        .unwrap_or(root)
        .join("import-backup")
        .join(chrono::Utc::now().format("%Y%m%dT%H%M%S").to_string())
}

/// Install a skill tree at `<root>/<name>/` honouring the conflict strategy. `tag` is the
/// plugin/source name used for the `rename` fallback. Nothing is written when `dry` is set.
pub fn install_skill_tree(
    src: &Path,
    root: &Path,
    name: &str,
    tag: &str,
    strat: Conflict,
    dry: bool,
    budget: &mut Budget,
) -> Result<Outcome> {
    let dest = root.join(name);
    let (final_name, outcome): (String, fn(String) -> Outcome) = if !dest.exists() {
        (name.to_string(), Outcome::Imported)
    } else if trees_equal(src, &dest) {
        return Ok(Outcome::Existing(name.to_string()));
    } else {
        match strat {
            Conflict::Skip => return Ok(Outcome::Conflict(name.to_string())),
            Conflict::Overwrite => (name.to_string(), Outcome::Overwritten),
            Conflict::Rename => {
                let a = format!("{name}-{tag}");
                if !root.join(&a).exists() {
                    (a, Outcome::Renamed)
                } else if trees_equal(src, &root.join(&a)) {
                    return Ok(Outcome::Existing(a));
                } else {
                    let h = format!("{name}-{}", short_hash(&format!("{tag}\0{name}")));
                    if root.join(&h).exists() {
                        if trees_equal(src, &root.join(&h)) {
                            return Ok(Outcome::Existing(h));
                        }
                        return Ok(Outcome::Conflict(name.to_string()));
                    }
                    (h, Outcome::Renamed)
                }
            }
        }
    };
    if dry {
        return Ok(outcome(final_name));
    }
    std::fs::create_dir_all(root)?;
    let stage = root.join(format!(
        ".staging-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    let res = (|| -> Result<()> {
        copy_tree(src, &stage, budget)?;
        let target = root.join(&final_name);
        if target.exists() {
            let bk = backup_dir(root);
            std::fs::create_dir_all(&bk)?;
            std::fs::rename(&target, bk.join(&final_name))
                .or_else(|_| -> std::io::Result<()> {
                    let mut b = Budget::default();
                    copy_tree(&target, &bk.join(&final_name), &mut b)
                        .map_err(|e| std::io::Error::other(e.to_string()))?;
                    std::fs::remove_dir_all(&target)
                })
                .context("back up replaced skill")?;
        }
        std::fs::rename(&stage, &target)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_dir_all(&stage);
    }
    res?;
    Ok(outcome(final_name))
}

// ---------------------------------------------------------------------------------------------
// MCP helpers

pub fn mcp_file() -> PathBuf {
    crate::paths::home().join("mcp.json")
}

fn secret_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "api-key",
        "authorization",
        "credential",
        "bearer",
        "private_key",
        "cookie",
    ]
    .iter()
    .any(|p| k.contains(p))
}

/// A value that is only a variable reference (`${VAR}` / `$VAR`) carries no secret.
fn is_reference(v: &str) -> bool {
    let t = v.trim();
    (t.starts_with("${")
        && t.ends_with('}')
        && t[2..t.len() - 1]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_'))
        || (t.starts_with('$')
            && t.len() > 1
            && t[1..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// Does this value resolve against a directory (package root / cwd) rather than `PATH`?
pub fn resolves_against_directory(v: &str) -> bool {
    if let Some(rest) = v.strip_prefix('-') {
        // a flag: only the value after the first `=` can carry a path
        return rest
            .split_once('=')
            .is_some_and(|(_, val)| resolves_against_directory(val));
    }
    if v.starts_with('@') || v.contains("://") || v.contains("git+") {
        return false;
    }
    if v == "." || v == ".." {
        return true;
    }
    if v.contains('/') || v.contains('\\') {
        return true;
    }
    const EXT: &[&str] = &[
        ".js", ".mjs", ".cjs", ".ts", ".py", ".rb", ".sh", ".bash", ".exe", ".bat", ".cmd", ".ps1",
        ".jar", ".php", ".pl",
    ];
    let lower = v.to_ascii_lowercase();
    EXT.iter().any(|e| lower.ends_with(e))
}

/// Normalise a foreign MCP server spec into a dev-team entry (`command/args/env` or `url/headers`).
/// Returns the entry and the number of secret-bearing fields stripped, or the refusal reason.
pub fn sanitize_server(spec: &Value, allow_pkg_paths: bool) -> Result<(Value, usize), String> {
    let o = spec.as_object().ok_or("server is not an object")?;
    let text = spec.to_string();
    if !allow_pkg_paths
        && (text.contains("${CLAUDE_PLUGIN_ROOT}")
            || text.contains("${PLUGIN_ROOT}")
            || text.contains("${CODEX_PLUGIN_ROOT}"))
    {
        return Err("the server resolves its program against the source package root, which conversion does not preserve".into());
    }
    let mut out = Map::new();
    let mut secrets = 0usize;
    let cmd = o.get("command").and_then(Value::as_str);
    let url = o
        .get("url")
        .or_else(|| o.get("serverUrl"))
        .and_then(Value::as_str);
    match (cmd, url) {
        (Some(c), _) => {
            if c.is_empty() {
                return Err("empty command".into());
            }
            if !allow_pkg_paths
                && !std::path::Path::new(c).is_absolute()
                && resolves_against_directory(c)
            {
                return Err(format!("package-relative: command `{}`", one_line(c)));
            }
            out.insert("command".into(), json!(c));
            let mut args = vec![];
            if let Some(a) = o.get("args") {
                let a = a.as_array().ok_or("args must be a list")?;
                for (i, x) in a.iter().enumerate() {
                    let s = x.as_str().ok_or("args must be strings")?;
                    if !allow_pkg_paths
                        && !std::path::Path::new(s).is_absolute()
                        && resolves_against_directory(s)
                    {
                        return Err(format!("package-relative: args[{i}]"));
                    }
                    args.push(json!(s));
                }
            }
            out.insert("args".into(), Value::Array(args));
            if let Some(cw) = o.get("cwd").and_then(Value::as_str) {
                if !allow_pkg_paths && !std::path::Path::new(cw).is_absolute() {
                    return Err("package-relative: cwd".into());
                }
                out.insert("cwd".into(), json!(cw));
            }
        }
        (None, Some(u)) => {
            crate::plugins::valid_url(u)?;
            out.insert("url".into(), json!(u));
            let t = o
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("streamable-http");
            let t = if t == "http" { "streamable-http" } else { t };
            out.insert("type".into(), json!(t));
        }
        (None, None) => return Err("entry names no transport (no command or url)".into()),
    }
    for (field, dest) in [("env", "env"), ("headers", "headers")] {
        if let Some(m) = o.get(field).and_then(Value::as_object) {
            let mut kept = Map::new();
            for (k, v) in m {
                let Some(s) = v.as_str() else { continue };
                if secret_key(k) && !is_reference(s) {
                    secrets += 1;
                } else {
                    kept.insert(k.clone(), json!(s));
                }
            }
            if !kept.is_empty() {
                out.insert(dest.into(), Value::Object(kept));
            }
        }
    }
    if let Some(u) = out.get("url").and_then(Value::as_str) {
        if u.contains("://")
            && (u.split('?').nth(1).is_some_and(|q| {
                q.to_ascii_lowercase().contains("token=") || q.to_ascii_lowercase().contains("key=")
            }))
        {
            return Err("url carries a credential in its query string".into());
        }
    }
    out.insert("disabled".into(), json!(true));
    Ok((Value::Object(out), secrets))
}

/// Write the entry about to be overwritten to `<dir of file>/imports/replaced/<stamp>/mcp_servers/<name>.json`
/// (the import restore guarantee). `Err` abandons the overwrite.
pub fn save_replaced(file: &Path, name: &str, old: &Value) -> Result<std::path::PathBuf> {
    let base = file.parent().unwrap_or_else(|| Path::new("."));
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dir = base
        .join("imports")
        .join("replaced")
        .join(stamp)
        .join("mcp_servers");
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(format!("{safe}.json"));
    std::fs::write(&dest, serde_json::to_string_pretty(old)?)?;
    Ok(dest)
}

/// Merge servers into `file` (`{"mcpServers": {...}}`), preserving every other key. Returns one
/// outcome per server. Writes atomically; nothing is written when `dry` or nothing changed.
pub fn merge_mcp(
    file: &Path,
    servers: &[(String, Value)],
    tag: &str,
    strat: Conflict,
    dry: bool,
) -> Result<Vec<Outcome>> {
    let mut doc: Value = match std::fs::read_to_string(file) {
        Ok(t) => serde_json::from_str(&t).with_context(|| format!("parse {}", file.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e).with_context(|| format!("read {}", file.display())),
    };
    let root = doc.as_object_mut().context("mcp.json is not an object")?;
    let map = root
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("mcpServers is not an object")?;
    let mut outs = vec![];
    let mut changed = false;
    for (name, spec) in servers {
        let same = |existing: &Value| {
            let mut a = existing.clone();
            let mut b = spec.clone();
            for v in [&mut a, &mut b] {
                if let Some(o) = v.as_object_mut() {
                    o.remove("disabled");
                }
            }
            a == b
        };
        match map.get(name) {
            None => {
                map.insert(name.clone(), spec.clone());
                outs.push(Outcome::Imported(name.clone()));
                changed = true;
            }
            Some(e) if same(e) => outs.push(Outcome::Existing(name.clone())),
            Some(_) => match strat {
                Conflict::Skip => outs.push(Outcome::Conflict(name.clone())),
                Conflict::Overwrite => {
                    // Keep what is being replaced; no restore copy means no overwrite.
                    let old = map.get(name).cloned().unwrap_or(Value::Null);
                    if !dry && save_replaced(file, name, &old).is_err() {
                        outs.push(Outcome::Conflict(name.clone()));
                    } else {
                        map.insert(name.clone(), spec.clone());
                        outs.push(Outcome::Overwritten(name.clone()));
                        changed = true;
                    }
                }
                Conflict::Rename => {
                    let a = format!("{name}-{tag}");
                    let b = format!("{name}-{}", short_hash(&spec.to_string()));
                    let pick = [a, b].into_iter().find(|n| match map.get(n) {
                        None => true,
                        Some(e) => same(e),
                    });
                    match pick {
                        Some(n) if map.contains_key(&n) => outs.push(Outcome::Existing(n)),
                        Some(n) => {
                            map.insert(n.clone(), spec.clone());
                            outs.push(Outcome::Renamed(n));
                            changed = true;
                        }
                        None => outs.push(Outcome::Conflict(name.clone())),
                    }
                }
            },
        }
    }
    if changed && !dry {
        if let Some(p) = file.parent() {
            std::fs::create_dir_all(p)?;
        }
        let tmp = file.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&doc)? + "\n")?;
        std::fs::rename(&tmp, file)?;
    }
    Ok(outs)
}

// ---------------------------------------------------------------------------------------------
// Plugin conversion

#[derive(Debug, Clone, Serialize)]
pub struct Mapped {
    pub kind: String,
    pub target: String,
    pub detail: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct Unmapped {
    pub kind: String,
    pub reason: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ImportReport {
    pub plugin: String,
    pub source_manifest: String,
    pub dry_run: bool,
    pub mapped: Vec<Mapped>,
    pub unmapped: Vec<Unmapped>,
    pub warnings: Vec<String>,
    pub skills: Vec<Outcome>,
    pub servers: Vec<Outcome>,
    pub secrets_stripped: usize,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub name: Option<String>,
    pub conflict: Conflict,
    pub dry_run: bool,
    /// Where skills land (default `paths::skills_dir()`).
    pub skills_root: PathBuf,
    /// Where servers land (default `mcp_file()`).
    pub mcp_file: PathBuf,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            name: None,
            conflict: Conflict::Skip,
            dry_run: false,
            skills_root: crate::paths::skills_dir(),
            mcp_file: mcp_file(),
        }
    }
}

fn read_json_bounded(p: &Path) -> Result<Value> {
    let md = std::fs::metadata(p).map_err(|e| ImportError {
        code: "manifest_unreadable",
        message: format!("{}: {e}", p.display()),
    })?;
    if md.len() > MAX_MANIFEST_BYTES {
        return refuse("manifest_unreadable", "manifest over 4 MiB");
    }
    let t = std::fs::read_to_string(p).map_err(|e| ImportError {
        code: "manifest_unreadable",
        message: e.to_string(),
    })?;
    match serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')) {
        Ok(v) => Ok(v),
        Err(_) => refuse(
            "manifest_not_json",
            format!("{} is not valid JSON", p.display()),
        ),
    }
}

fn is_link(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
}

/// Locate the manifest: root `plugin.json` with an agent-plugins `$schema`, else the first
/// `.*-plugin/plugin.json` in sorted order. Neither may be a link.
pub fn find_manifest(root: &Path) -> Result<(PathBuf, String)> {
    let top = root.join("plugin.json");
    if top.is_file() && !is_link(&top) {
        if let Ok(v) = read_json_bounded(&top) {
            if v.get("$schema")
                .and_then(Value::as_str)
                .is_some_and(|s| s.starts_with(crate::plugins::SCHEMA_PREFIX))
            {
                return Ok((top, "plugin.json".into()));
            }
        }
    }
    let mut dirs: Vec<String> = std::fs::read_dir(root)?
        .flatten()
        .take(MAX_DIR_ENTRIES)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with('.') && n.ends_with("-plugin"))
        .collect();
    dirs.sort();
    for d in dirs {
        let p = root.join(&d).join("plugin.json");
        if p.is_file() && !is_link(&p) && !is_link(&root.join(&d)) {
            return Ok((p, format!("{d}/plugin.json")));
        }
    }
    refuse(
        "manifest_not_found",
        "no plugin.json or .*-plugin/plugin.json found",
    )
}

/// Validate a declared package path and return it resolved under the root.
fn declared_path(root_real: &Path, raw: &str) -> Result<PathBuf> {
    let bad = !raw.starts_with("./")
        || raw.contains('\\')
        || raw.split('/').any(|s| s == "..")
        || raw.contains('\0');
    if bad {
        return refuse(
            "invalid_declared_path",
            format!(
                "`{}` must start with ./ and stay inside the package",
                one_line(raw)
            ),
        );
    }
    let p = root_real.join(raw.trim_start_matches("./"));
    // link check on the declared path before any resolve
    let mut cur = root_real.to_path_buf();
    for seg in raw
        .trim_start_matches("./")
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
    {
        cur.push(seg);
        if is_link(&cur) {
            return refuse(
                "resource_outside_root",
                format!("`{}` passes through a link", one_line(raw)),
            );
        }
    }
    match p.canonicalize() {
        Ok(r) if r.starts_with(root_real) => Ok(r),
        Ok(_) => refuse(
            "resource_outside_root",
            format!("`{}` resolves outside the package", one_line(raw)),
        ),
        Err(_) => Ok(p),
    }
}

fn as_list(v: &Value) -> Vec<&Value> {
    match v {
        Value::Array(a) => a.iter().collect(),
        o => vec![o],
    }
}

/// Breadth-first skill discovery under `start`; stops descending at a directory holding `SKILL.md`.
fn find_skills(start: &Path, found: &mut Vec<PathBuf>, warnings: &mut Vec<String>) {
    let mut q: VecDeque<(PathBuf, usize)> = VecDeque::new();
    q.push_back((start.to_path_buf(), 0));
    let mut seen_dirs = 0usize;
    while let Some((d, depth)) = q.pop_front() {
        if is_link(&d) {
            continue;
        }
        if d.join("SKILL.md").is_file() && !is_link(&d.join("SKILL.md")) {
            if found.len() >= MAX_SKILLS {
                warnings.push(format!(
                    "skill ceiling of {MAX_SKILLS} reached; remaining skills not imported"
                ));
                return;
            }
            found.push(d);
            continue;
        }
        if depth >= MAX_DEPTH {
            warnings.push(format!(
                "skill tree depth limit {MAX_DEPTH} reached under {}",
                one_line(&d.to_string_lossy())
            ));
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        let mut kids: Vec<PathBuf> = rd
            .flatten()
            .take(MAX_DIR_ENTRIES)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        kids.sort();
        for k in kids {
            seen_dirs += 1;
            if seen_dirs > MAX_SKILL_DIRS {
                warnings.push("skill search frontier ceiling reached".into());
                return;
            }
            q.push_back((k, depth + 1));
        }
    }
}

fn normalize_name(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        let c = if c.is_ascii_alphanumeric() { c } else { '-' };
        if c == '-' && (out.is_empty() || out.ends_with('-')) {
            continue;
        }
        out.push(c);
    }
    out.trim_end_matches('-').chars().take(64).collect()
}

/// Convert and install a plugin package.
pub fn import_plugin(src: &Path, opts: &Options) -> Result<ImportReport> {
    if is_link(src) || !src.is_dir() {
        return refuse(
            "source_not_a_directory",
            format!("{} is not a directory", src.display()),
        );
    }
    let root_real = src.canonicalize()?;
    let (manifest_path, manifest_rel) = find_manifest(&root_real)?;
    let m = read_json_bounded(&manifest_path)?;
    let mo = match m.as_object() {
        Some(o) => o,
        None => return refuse("manifest_not_object", "manifest must be a JSON object"),
    };
    let raw_name = mo.get("name").and_then(Value::as_str).unwrap_or("");
    let name = match &opts.name {
        Some(n) => n.clone(),
        None => normalize_name(raw_name),
    };
    if name.is_empty() || !valid_skill_name(&name) {
        return refuse(
            "invalid_app_name",
            "plugin name does not fold to a valid kebab-case name; pass --name",
        );
    }
    let mut rep = ImportReport {
        plugin: name.clone(),
        source_manifest: manifest_rel,
        dry_run: opts.dry_run,
        ..Default::default()
    };
    const READ: &[&str] = &[
        "$schema",
        "name",
        "version",
        "description",
        "author",
        "license",
        "keywords",
        "skills",
        "mcpServers",
        "apps",
        "hooks",
        "commands",
        "agents",
        "interface",
        "homepage",
        "repository",
        "extensions",
        "lspServers",
    ];
    for k in mo.keys() {
        if !READ.contains(&k.as_str()) {
            rep.warnings
                .push(format!("manifest field `{}` is not read", one_line(k)));
        }
    }
    // --- skills ---
    let mut roots: Vec<PathBuf> = vec![];
    match mo.get("skills") {
        Some(v) => {
            for item in as_list(v) {
                let Some(s) = item.as_str() else {
                    rep.warnings
                        .push("skills entry is not a string path".into());
                    continue;
                };
                roots.push(declared_path(&root_real, s)?);
            }
        }
        None => {
            let d = root_real.join("skills");
            if d.is_dir() && !is_link(&d) {
                roots.push(d);
            }
        }
    }
    let mut dirs = vec![];
    for r in &roots {
        if r.is_dir() {
            find_skills(r, &mut dirs, &mut rep.warnings);
        } else {
            rep.warnings.push(format!(
                "skills path {} is not a directory",
                one_line(&r.to_string_lossy())
            ));
        }
    }
    let mut taken: HashSet<String> = HashSet::new();
    let mut budget = Budget::default();
    for d in dirs {
        let text = std::fs::read_to_string(d.join("SKILL.md")).unwrap_or_default();
        let fm = frontmatter(&text).unwrap_or_default();
        let dir_name = d
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let sname = fm
            .get("name")
            .map(|n| normalize_name(n))
            .filter(|n| valid_skill_name(n))
            .unwrap_or_else(|| normalize_name(&dir_name));
        if !valid_skill_name(&sname) {
            rep.warnings.push(format!(
                "skill folder `{}` has no usable name; skipped",
                one_line(&dir_name)
            ));
            continue;
        }
        if !taken.insert(sname.clone()) {
            rep.warnings
                .push(format!("duplicate skill `{sname}` skipped"));
            continue;
        }
        let out = install_skill_tree(
            &d,
            &opts.skills_root,
            &sname,
            &name,
            opts.conflict,
            opts.dry_run,
            &mut budget,
        )?;
        rep.skills.push(out);
    }
    for n in std::mem::take(&mut budget.skipped) {
        rep.warnings.push(n);
    }
    if budget.skipped_overflow > 0 {
        rep.warnings
            .push(format!("{} more entries skipped", budget.skipped_overflow));
    }
    if !rep.skills.is_empty() {
        rep.mapped.push(Mapped {
            kind: "skills".into(),
            target: opts.skills_root.display().to_string(),
            detail: format!("{} skill(s)", rep.skills.len()),
        });
    }
    // --- mcp servers ---
    let mut raw_servers: Vec<(String, Value)> = vec![];
    let mut collect = |v: &Value, rep: &mut ImportReport| {
        let map = v
            .get("mcpServers")
            .and_then(Value::as_object)
            .or_else(|| v.as_object());
        if let Some(map) = map {
            for (k, s) in map {
                if s.is_object() {
                    raw_servers.push((k.clone(), s.clone()));
                } else if k != "$schema" {
                    rep.warnings
                        .push(format!("mcp entry `{}` is not an object", one_line(k)));
                }
            }
        }
    };
    match mo.get("mcpServers") {
        Some(Value::String(p)) => {
            let path = declared_path(&root_real, p)?;
            collect(&read_json_bounded(&path)?, &mut rep);
        }
        Some(v @ Value::Object(_)) => collect(v, &mut rep),
        Some(_) => rep
            .warnings
            .push("mcpServers must be a path or an object".into()),
        None => {
            let p = root_real.join(".mcp.json");
            if p.is_file() && !is_link(&p) {
                collect(&read_json_bounded(&p)?, &mut rep);
            }
        }
    }
    let mut ok: Vec<(String, Value)> = vec![];
    for (i, (sname, spec)) in raw_servers.into_iter().enumerate() {
        if i >= MAX_SERVERS {
            rep.warnings
                .push(format!("server ceiling of {MAX_SERVERS} reached"));
            break;
        }
        match sanitize_server(&spec, false) {
            Ok((v, n)) => {
                rep.secrets_stripped += n;
                ok.push((format!("{name}-{}", normalize_name(&sname)), v));
            }
            Err(why) => rep.unmapped.push(Unmapped {
                kind: "mcp_server".into(),
                reason: one_line(&why),
                detail: format!("mcpServers[{}]", one_line(&sname)),
            }),
        }
    }
    if !ok.is_empty() {
        rep.servers = merge_mcp(&opts.mcp_file, &ok, &name, opts.conflict, opts.dry_run)?;
        rep.mapped.push(Mapped {
            kind: "mcp_servers".into(),
            target: opts.mcp_file.display().to_string(),
            detail: format!("{} server(s), written disabled", rep.servers.len()),
        });
    }
    // --- reported, never converted ---
    for (key, dir, why) in [
        (
            "hooks",
            "hooks",
            "hook commands are foreign code and are not converted",
        ),
        ("apps", "", "connector apps are not supported"),
        ("commands", "commands", "slash commands are not converted"),
        (
            "agents",
            "agents",
            "plugin agents are not converted; use `dev-team import` for agent files",
        ),
        ("lspServers", "", "LSP servers are not supported"),
    ] {
        if mo.contains_key(key) || (!dir.is_empty() && root_real.join(dir).is_dir()) {
            rep.unmapped.push(Unmapped {
                kind: key.into(),
                reason: why.into(),
                detail: String::new(),
            });
        }
    }
    if mo.get("skills").is_none()
        && rep.skills.is_empty()
        && rep.servers.is_empty()
        && rep.unmapped.is_empty()
    {
        rep.warnings
            .push("package contributed nothing importable".into());
    }
    Ok(rep)
}

pub fn render_report(r: &ImportReport) -> String {
    let mut s = format!(
        "plugin {} ({}){}\n",
        one_line(&r.plugin),
        one_line(&r.source_manifest),
        if r.dry_run { " [dry run]" } else { "" }
    );
    for o in &r.skills {
        s.push_str(&format!("  skill {:<11} {}\n", o.label(), o.name()));
    }
    for o in &r.servers {
        s.push_str(&format!(
            "  mcp   {:<11} {} (disabled; review then enable)\n",
            o.label(),
            o.name()
        ));
    }
    for u in &r.unmapped {
        s.push_str(&format!(
            "  not mapped: {} - {} {}\n",
            u.kind, u.reason, u.detail
        ));
    }
    for w in &r.warnings {
        s.push_str(&format!("  warning: {}\n", one_line(w)));
    }
    if r.secrets_stripped > 0 {
        s.push_str(&format!(
            "  {} secret-bearing field(s) stripped\n",
            r.secrets_stripped
        ));
    }
    s
}

/// `dev-team plugins import <dir>`.
pub fn run_cli(
    src: &Path,
    name: Option<String>,
    conflict: &str,
    dry: bool,
    json_out: bool,
) -> Result<()> {
    let conflict: Conflict = conflict.parse().map_err(|e: String| anyhow::anyhow!(e))?;
    let rep = import_plugin(
        src,
        &Options {
            name,
            conflict,
            dry_run: dry,
            ..Default::default()
        },
    );
    let rep = match rep {
        Ok(r) => r,
        Err(e) => {
            if let Some(ie) = e.downcast_ref::<ImportError>() {
                bail!("{}: {}", ie.code, one_line(&ie.message));
            }
            return Err(e);
        }
    };
    if json_out {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        print!("{}", render_report(&rep));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn w(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }
    fn skill(n: &str) -> String {
        format!("---\nname: {n}\ndescription: d\n---\nbody")
    }
    fn opts(t: &Path) -> Options {
        Options {
            name: None,
            conflict: Conflict::Skip,
            dry_run: false,
            skills_root: t.join("home/skills"),
            mcp_file: t.join("home/mcp.json"),
        }
    }

    #[test]
    fn imports_codex_style_plugin() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("pkg");
        w(
            &p.join(".codex-plugin/plugin.json"),
            r#"{"name":"Acme Tracker","skills":"./skills/","mcpServers":{
              "ok":{"command":"npx","args":["-y","@scope/pkg"],"env":{"API_TOKEN":"abc123","MODE":"x"}},
              "rel":{"command":"node","args":["./server.js"]},
              "root":{"command":"npx","args":["${CLAUDE_PLUGIN_ROOT}/x"]},
              "nothing":{},
              "web":{"url":"https://e.com/mcp","headers":{"Authorization":"Bearer zzz","X-A":"1"}}},
              "hooks":"./hooks.json","apps":"./.app.json","homepage":"h","weird":1}"#,
        );
        w(&p.join("skills/a/SKILL.md"), &skill("a"));
        w(&p.join("skills/a/sub/ref.md"), "ref");
        w(&p.join("skills/group/b/SKILL.md"), &skill("b"));
        let rep = import_plugin(&p, &opts(t.path())).unwrap();
        assert_eq!(rep.plugin, "acme-tracker");
        assert_eq!(rep.skills.len(), 2);
        assert!(t.path().join("home/skills/a/sub/ref.md").is_file());
        assert!(t.path().join("home/skills/b/SKILL.md").is_file());
        assert_eq!(rep.servers.len(), 2);
        assert_eq!(rep.secrets_stripped, 2);
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(t.path().join("home/mcp.json")).unwrap())
                .unwrap();
        let s = &doc["mcpServers"]["acme-tracker-ok"];
        assert_eq!(s["disabled"], true);
        assert_eq!(s["env"], json!({"MODE":"x"}));
        assert!(doc["mcpServers"]["acme-tracker-web"]["headers"]
            .get("Authorization")
            .is_none());
        assert_eq!(
            rep.unmapped
                .iter()
                .filter(|u| u.kind == "mcp_server")
                .count(),
            3
        );
        assert!(rep.unmapped.iter().any(|u| u.kind == "hooks"));
        assert!(rep.unmapped.iter().any(|u| u.kind == "apps"));
        assert!(rep.warnings.iter().any(|w| w.contains("weird")));
        // idempotent
        let again = import_plugin(&p, &opts(t.path())).unwrap();
        assert!(again.skills.iter().all(|o| o.label() == "existing"));
        assert!(again.servers.iter().all(|o| o.label() == "existing"));
    }

    #[test]
    fn dry_run_writes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("pkg");
        w(
            &p.join("plugin.json"),
            r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"x"}"#,
        );
        w(&p.join("skills/a/SKILL.md"), &skill("a"));
        w(
            &p.join(".mcp.json"),
            r#"{"mcpServers":{"s":{"command":"uvx","args":["srv"]}}}"#,
        );
        let mut o = opts(t.path());
        o.dry_run = true;
        let r = import_plugin(&p, &o).unwrap();
        assert_eq!(r.skills[0].label(), "imported");
        assert_eq!(r.servers.len(), 1);
        assert!(!t.path().join("home").exists());
    }

    #[test]
    fn conflict_strategies() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("pkg");
        w(&p.join(".claude-plugin/plugin.json"), r#"{"name":"pl"}"#);
        w(&p.join("skills/a/SKILL.md"), &skill("a"));
        let mut o = opts(t.path());
        w(&o.skills_root.join("a/SKILL.md"), "mine");
        let r = import_plugin(&p, &o).unwrap();
        assert_eq!(r.skills[0].label(), "conflict");
        assert_eq!(
            fs::read_to_string(o.skills_root.join("a/SKILL.md")).unwrap(),
            "mine"
        );
        o.conflict = Conflict::Rename;
        let r = import_plugin(&p, &o).unwrap();
        assert_eq!(r.skills[0], Outcome::Renamed("a-pl".into()));
        assert!(o.skills_root.join("a-pl/SKILL.md").is_file());
        o.conflict = Conflict::Overwrite;
        let r = import_plugin(&p, &o).unwrap();
        assert_eq!(r.skills[0].label(), "overwritten");
        assert!(fs::read_to_string(o.skills_root.join("a/SKILL.md"))
            .unwrap()
            .contains("body"));
        assert!(!fs::read_dir(&o.skills_root)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".staging")));
    }

    #[test]
    fn declared_path_containment() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("pkg");
        for bad in ["skills", "../x", "./../x", "/etc", "./a/../../b", ".\\x"] {
            w(
                &p.join("plugin.json"),
                &format!(r#"{{"name":"x","skills":{}}}"#, json!(bad)),
            );
            let _ = fs::remove_file(p.join("plugin.json"));
            w(
                &p.join(".codex-plugin/plugin.json"),
                &format!(r#"{{"name":"x","skills":{}}}"#, json!(bad)),
            );
            let e = import_plugin(&p, &opts(t.path())).unwrap_err();
            assert_eq!(
                e.downcast_ref::<ImportError>().unwrap().code,
                "invalid_declared_path",
                "{bad}"
            );
        }
        assert!(!t.path().join("home").exists());
    }

    #[cfg(unix)]
    #[test]
    fn links_are_skipped_not_followed() {
        let t = tempfile::tempdir().unwrap();
        let secret = t.path().join("secret.txt");
        w(&secret, "private");
        let p = t.path().join("pkg");
        w(&p.join(".codex-plugin/plugin.json"), r#"{"name":"x"}"#);
        w(&p.join("skills/a/SKILL.md"), &skill("a"));
        std::os::unix::fs::symlink(&secret, p.join("skills/a/leak.txt")).unwrap();
        let r = import_plugin(&p, &opts(t.path())).unwrap();
        assert!(!t.path().join("home/skills/a/leak.txt").exists());
        assert!(r.warnings.iter().any(|w| w.contains("link skipped")));
        // a linked declared path is refused
        w(
            &p.join(".codex-plugin/plugin.json"),
            r#"{"name":"x","skills":"./ln"}"#,
        );
        std::os::unix::fs::symlink(t.path(), p.join("ln")).unwrap();
        let e = import_plugin(&p, &opts(t.path())).unwrap_err();
        assert_eq!(
            e.downcast_ref::<ImportError>().unwrap().code,
            "resource_outside_root"
        );
        // a linked source root is refused
        let l = t.path().join("linkroot");
        std::os::unix::fs::symlink(&p, &l).unwrap();
        let e = import_plugin(&l, &opts(t.path())).unwrap_err();
        assert_eq!(
            e.downcast_ref::<ImportError>().unwrap().code,
            "source_not_a_directory"
        );
    }

    #[test]
    fn refusals() {
        let t = tempfile::tempdir().unwrap();
        let e = import_plugin(&t.path().join("none"), &opts(t.path())).unwrap_err();
        assert_eq!(
            e.downcast_ref::<ImportError>().unwrap().code,
            "source_not_a_directory"
        );
        let p = t.path().join("p");
        fs::create_dir_all(&p).unwrap();
        let e = import_plugin(&p, &opts(t.path())).unwrap_err();
        assert_eq!(
            e.downcast_ref::<ImportError>().unwrap().code,
            "manifest_not_found"
        );
        w(&p.join(".x-plugin/plugin.json"), "{nope");
        let e = import_plugin(&p, &opts(t.path())).unwrap_err();
        assert_eq!(
            e.downcast_ref::<ImportError>().unwrap().code,
            "manifest_not_json"
        );
        w(&p.join(".x-plugin/plugin.json"), r#"{"name":"!!!"}"#);
        let e = import_plugin(&p, &opts(t.path())).unwrap_err();
        assert_eq!(
            e.downcast_ref::<ImportError>().unwrap().code,
            "invalid_app_name"
        );
    }

    #[test]
    fn package_relative_detection() {
        for v in [
            "bin/server",
            ".\\bin\\x",
            ".",
            "..",
            "server.js",
            "app.py",
            "--config=./local/x",
            "--plugin=bin/s",
        ] {
            assert!(resolves_against_directory(v), "{v}");
        }
        for v in [
            "npx",
            "-y",
            "@scope/pkg",
            "git+https://x/y",
            "some-mcp@latest",
            "python3.11",
            "--quiet",
            "--pkg=@scope/x",
            "--src=git+https://x/y",
        ] {
            assert!(!resolves_against_directory(v), "{v}");
        }
    }

    #[test]
    fn merge_mcp_preserves_and_strategies() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("mcp.json");
        fs::write(&f, r#"{"keep":1,"mcpServers":{"a":{"command":"x"}}}"#).unwrap();
        let s = vec![("a".to_string(), json!({"command":"y","disabled":true}))];
        let o = merge_mcp(&f, &s, "t", Conflict::Skip, false).unwrap();
        assert_eq!(o[0].label(), "conflict");
        let o = merge_mcp(&f, &s, "t", Conflict::Rename, false).unwrap();
        assert_eq!(o[0], Outcome::Renamed("a-t".into()));
        let d: Value = serde_json::from_str(&fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(d["keep"], 1);
        assert!(d["mcpServers"]["a-t"].is_object());
        let o = merge_mcp(&f, &s, "t", Conflict::Overwrite, false).unwrap();
        assert_eq!(o[0].label(), "overwritten");
        // the replaced entry was copied aside first
        let replaced: Vec<_> = walkdir::WalkDir::new(t.path().join("imports/replaced"))
            .into_iter()
            .flatten()
            .filter(|e| e.file_name() == "a.json")
            .collect();
        assert_eq!(replaced.len(), 1);
        assert!(fs::read_to_string(replaced[0].path())
            .unwrap()
            .contains("\"x\""));
        // a failed restore copy downgrades the overwrite to a conflict
        let t2 = tempfile::tempdir().unwrap();
        let f2 = t2.path().join("mcp.json");
        fs::write(&f2, r#"{"mcpServers":{"a":{"command":"x"}}}"#).unwrap();
        fs::write(t2.path().join("imports"), "a file where a dir must go").unwrap();
        let o2 = merge_mcp(&f2, &s, "t", Conflict::Overwrite, false).unwrap();
        assert_eq!(o2[0].label(), "conflict");
        assert!(fs::read_to_string(&f2).unwrap().contains("\"x\""));
        let o = merge_mcp(&f, &s, "t", Conflict::Skip, false).unwrap();
        assert_eq!(o[0].label(), "existing");
    }

    #[test]
    fn sanitize_rules() {
        assert!(sanitize_server(&json!({"url":"http://evil.com/x"}), false).is_err());
        assert!(sanitize_server(&json!({"url":"https://e.com/x?token=abc"}), false).is_err());
        let (v, n) = sanitize_server(
            &json!({"command":"npx","env":{"KEY_TOKEN":"${TOK}","DB_PASSWORD":"p"}}),
            false,
        )
        .unwrap();
        assert_eq!(n, 1);
        assert_eq!(v["env"]["KEY_TOKEN"], "${TOK}");
        assert!(sanitize_server(
            &json!({"command":"/usr/bin/node","args":["/opt/x.js"]}),
            false
        )
        .is_ok());
    }
}
